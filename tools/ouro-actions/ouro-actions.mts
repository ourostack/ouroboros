// Ouro's one action model: declare an action once, generate every surface from it, and fail CI when a surface drifts.
//
// One declaration per action (id, typed input and output, consent class, the person's label and description, the
// agent's description) projects to: a defineCommand definition (CLI, --json, MCP, in web's AX kit), an MCP tool, a
// WebMCP tool, web's defineComponentAx and bindAx entries with each control's props, an App Intent, a SwiftUI button
// and a Reins action. A person-only action refuses on every agent door with one typed refusal. A call comes in by the
// person's door (their press) or an agent's; a press also has an origin (pointer, keyboard or assistive technology),
// which the call's record keeps and the handler never sees (PRESS_ORIGINS, docs/decisions/2026-12-13-press-origin.md).
// Design: docs/superpowers/specs/2026-11-13-one-action-model-design.md. Adopter guide: docs/guides/actions.md.
//
// This file imports only node: modules, so an app vendors it as it is (dist/actions/ouro-actions.mts in a core
// release, pinned by hash) and runs it with Node 22.18 or later:
//   node ouro-actions.mts generate <actions.mts> <dir>      write every projection into <dir>
//   node ouro-actions.mts check <actions.mts> <dir>         fail when <dir> differs from what generate writes
//   node ouro-actions.mts compare-mcp <actions.mts> <tools.json>  fail when a live MCP tools/list differs
import { readdir, readFile, mkdir, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

/** The generator's version, written into every generated file; it is core's version. */
export const ACTIONS_VERSION = "1.18.44";
const GENERATOR = `ouro-actions ${ACTIONS_VERSION}`;

// ---------------------------------------------------------------------------------------------------------------
// The declaration
// ---------------------------------------------------------------------------------------------------------------

/**
 * What an action needs before it runs:
 * - `read`: changes nothing;
 * - `write`: changes only the person's own space;
 * - `consequential`: reaches other people or can't be taken back, so an agent prepares it and the person says yes;
 * - `person-only`: the person must start it themselves, and every agent door refuses it.
 */
export const CONSENTS = Object.freeze(["read", "write", "consequential", "person-only"] as const);
export type Consent = (typeof CONSENTS)[number];

interface FieldBase {
  /** The person's word for it: a form label, an App Intent parameter's title. */
  label: string;
  /** What it is, for an agent: the JSON Schema description, the CLI flag's help. */
  description: string;
  optional?: boolean;
  /**
   * Input only: the question Siri asks the person when this required value is missing, such as "What should I add to
   * your shopping list?" (the App Intent parameter's requestValueDialog).
   */
  ask?: string;
  /**
   * Input only: a field only programs send, such as an idempotency key or a server-side owner. MCP, WebMCP and the CLI
   * carry it; the App Intent and Reins, which stand for the person, leave it out, and in the Swift input it is optional
   * and nil. A required protocol-only field (an existing tool's required idempotency key) is one the app's handler
   * supplies when the person's door leaves it nil.
   */
  protocolOnly?: boolean;
  /**
   * Output only: the App Intent hands this field to Shortcuts as its result (`ReturnsValue`). One per action, required,
   * a string, number, integer or boolean.
   */
  returned?: boolean;
  /**
   * Input only, and optional: the CLI flag's name when the field's own kebab-case name is a flag web's kit already
   * takes, such as `flag: "plan-only"` for an existing MCP input named `dryRun`. `fromCli` renames it back.
   */
  flag?: string;
  /** Input only, and optional: the value may also be null, which a program sends to clear it (JSON Schema's `null`). */
  nullable?: boolean;
  /**
   * Input only, and optional: the property name the field has on the JSON wire (MCP, WebMCP), when the existing tool's
   * input is named differently from the declaration's camelCase name, such as `wire: "has_instructions"` for
   * `hasInstructions`. Only the JSON property changes; the other projections keep the declaration's name.
   */
  wire?: string;
}
/** A JSON Schema `format` a string can name; MCP and WebMCP carry it, and the CLI and Swift take the string as it is. */
export const STRING_FORMATS = Object.freeze(["date-time", "date", "uri", "email"] as const);
export interface StringField extends FieldBase {
  kind: "string";
  /**
   * Input only: the field is a positional CLI word, not a flag. A required one comes first; an optional one may follow
   * other optional ones, and no required one may follow it, since a positional can't be skipped. Not for a number,
   * boolean, list, group or one-of.
   */
  arg?: boolean;
  /** The longest the string may be, in characters (JSON Schema's `maxLength`). */
  maxLength?: number;
  /** A regular expression the string must match (JSON Schema's `pattern`), written as the source text, unanchored. */
  pattern?: string;
  format?: (typeof STRING_FORMATS)[number];
  /**
   * Input only: the app's own App Entity type, such as `"MarkdownDocumentEntity"`. The App Intent's parameter takes it, so
   * Shortcuts shows its picker; Input, MCP and the CLI keep a string, its `id`. The type must be `public`, with
   * `init(id: String)` and `id: String`.
   */
  entity?: string;
  /**
   * Input only: the value is long text, such as Markdown or a message. The App Intent's parameter opens a multiline editor
   * (`String.IntentInputOptions(multiline: true)`), and the description MCP, WebMCP and the CLI show says it may run over
   * several lines. Not for a positional `arg`, an `entity` or a `protocolOnly` field.
   */
  multiline?: boolean;
  /**
   * Input only: this string is an id the person never reads, such as `rcp_lemon_orzo`, and `shownAs` names the optional
   * sibling input string that carries their word for it, such as `recipeTitle`. A confirm sheet shows that name in its
   * place, with the id beside it as `raw`. The agent prepares both; the app's own resolver (A2UI `label`) can override
   * the name from its own data. MCP, the CLI and the App Intent just see two inputs, so a tool that doesn't want the
   * name there uses the resolver alone.
   */
  shownAs?: string;
  /**
   * Input only, and optional: the value the field takes when the person or program leaves it out, typed as the field's
   * value. It is written into the JSON Schema, the CLI's args or flags and the usage line; the handler applies it.
   */
  default?: string;
}
export interface NumberField extends FieldBase {
  kind: "number" | "integer";
  min?: number;
  /**
   * The value must be more than this: `exclusiveMinimum: 0` for a scale factor, which can be 0.5 and never 0. Use it in
   * place of `min`. The JSON Schemas carry it as `exclusiveMinimum`, and the Swift refuses an input outside it.
   */
  exclusiveMinimum?: number;
  max?: number;
  /** Input only, and optional: the value left out takes; within the field's limits, and a whole number for an integer. */
  default?: number;
}
export interface BooleanField extends FieldBase {
  kind: "boolean";
  /** The one value it takes: `const: true` is an explicit confirmation a program must send, such as `confirmNoCover`. */
  const?: true;
  /** Input only, and optional: the value left out takes, a boolean (true when `const` is true). */
  default?: boolean;
}
/** An enum takes `arg` as a string does; its `values` ride along in the CLI's args and in the MCP and WebMCP schemas. */
export interface EnumField<V extends string = string> extends FieldBase {
  kind: "enum";
  values: readonly V[];
  /** Input only: a positional CLI word, with the same placement rules as a string's `arg`. */
  arg?: boolean;
  /** Input only, and optional: the value left out takes, one of `values`. */
  default?: V;
}
/**
 * The structured fields, for an existing MCP tool's inputs that a person's door can't carry: a list of values, a group
 * of named fields, or one of several shapes. They are protocol-only input fields: MCP and WebMCP carry their JSON
 * Schema and the CLI takes them as JSON; the App Intent, Reins and the Swift input leave them out. A list without `of`, or a
 * group without `fields`, is free-form: any JSON array, or any JSON object, for an existing MCP tool's input that takes one
 * without a shape.
 */
export interface ListField extends FieldBase { kind: "list"; of?: Field; minItems?: number; maxItems?: number; default?: never }
export interface GroupField extends FieldBase { kind: "group"; fields?: Fields; default?: never }
/**
 * `combinator` is JSON Schema's `oneOf` (the default: exactly one option matches) or `anyOf` (one or more match; the
 * options take the field's description, and their own are left out).
 */
export interface OneOfField extends FieldBase { kind: "one-of"; options: readonly Field[]; combinator?: "oneOf" | "anyOf"; default?: never }
export type Field = StringField | NumberField | BooleanField | EnumField | ListField | GroupField | OneOfField;
export type Fields = Readonly<Record<string, Field>>;

type Opt = { optional?: boolean };
/**
 * Field builders. `arg: true` makes a string or enum input field a positional CLI word instead of a flag: web's words are
 * strings, and an enum's values are what the word may be. Required words come before optional ones.
 */
export const field = Object.freeze({
  string: <O extends Omit<StringField, "kind">>(o: O) => ({ ...o, kind: "string" as const }),
  number: <O extends Omit<NumberField, "kind">>(o: O) => ({ ...o, kind: "number" as const }),
  integer: <O extends Omit<NumberField, "kind">>(o: O) => ({ ...o, kind: "integer" as const }),
  boolean: <O extends Omit<BooleanField, "kind">>(o: O) => ({ ...o, kind: "boolean" as const }),
  enum: <const V extends string, O extends Omit<EnumField<V>, "kind">>(o: O & { values: readonly V[] }) => ({ ...o, kind: "enum" as const }),
  /** A list of values, each the field `of` describes (its label and description describe one item). */
  list: <const O extends Omit<ListField, "kind">>(o: O) => ({ ...o, kind: "list" as const }),
  /** A group of named fields: a JSON object, nothing extra. */
  group: <const O extends Omit<GroupField, "kind">>(o: O) => ({ ...o, kind: "group" as const }),
  /** Exactly one of several shapes, such as a number of days or the word "never" (JSON Schema's `oneOf`). */
  oneOf: <const O extends Omit<OneOfField, "kind">>(o: O) => ({ ...o, kind: "one-of" as const }),
});
const KINDS = Object.freeze(["string", "number", "integer", "boolean", "enum", "list", "group", "one-of"]);
const STRUCTURED = Object.freeze(["list", "group", "one-of"]);
/** The options only some kinds take; `checkField` says where the rest belong, with a reason of their own. */
const KIND_OPTIONS: Readonly<Record<string, readonly string[]>> = Object.freeze({
  maxLength: ["string"], pattern: ["string"], format: ["string"], min: ["number", "integer"], max: ["number", "integer"], const: ["boolean"], values: ["enum"],
  of: ["list"], minItems: ["list"], maxItems: ["list"], fields: ["group"], options: ["one-of"], combinator: ["one-of"],
});
const FIELD_OPTIONS = ["kind", "label", "description", "optional", "ask", "protocolOnly", "returned", "flag", "nullable", "wire", "arg", "entity", "multiline", "shownAs", "default", "exclusiveMinimum", ...Object.keys(KIND_OPTIONS)];
const ACTION_OPTIONS = ["id", "consent", "label", "description", "agent", "when", "errors", "confirm", "input", "output", "personOnly", "reaches", "source", "cli", "opensApp", "destructive", "idempotent", "openInput", "names", "cliWords"];

function optionDistance(a: string, b: string): number {
  const rows = Array.from({ length: a.length + 1 }, (_, i) => Array<number>(b.length + 1).fill(0));
  for (let i = 0; i <= a.length; i++) rows[i]![0] = i;
  for (let j = 0; j <= b.length; j++) rows[0]![j] = j;
  for (let i = 1; i <= a.length; i++) {
    for (let j = 1; j <= b.length; j++) {
      rows[i]![j] = Math.min(rows[i - 1]![j]! + 1, rows[i]![j - 1]! + 1, rows[i - 1]![j - 1]! + (a[i - 1] === b[j - 1] ? 0 : 1));
      if (i > 1 && j > 1 && a[i - 1] === b[j - 2] && a[i - 2] === b[j - 1]) rows[i]![j] = Math.min(rows[i]![j]!, rows[i - 2]![j - 2]! + 1);
    }
  }
  return rows[a.length]![b.length]!;
}

/** Refuses an option nothing reads, naming the one it looks like: a misspelled `confirm` would ask the person something else. */
function checkOptions(at: string, value: object, options: readonly string[]): void {
  for (const key of Object.keys(value)) {
    if (options.includes(key)) continue;
    const nearest = options.map((option) => ({ option, distance: optionDistance(key, option) })).reduce((best, next) => (next.distance < best.distance ? next : best));
    // A longer word for an option, such as maximum for max, is too far to count as a misspelling.
    const near = nearest.distance <= key.length / 2 ? nearest.option : options.find((option) => key.startsWith(option));
    throw new Error(`${at}: ${key} is not an option. Fix: ${near ? `did you mean ${near}?` : `drop ${key}, or use one of ${options.join(", ")}.`}`);
  }
}
const isStructured = (f: Field) => STRUCTURED.includes(f.kind);
/** A positional CLI word: a string or enum input field declared `arg: true`. */
const isArg = (f: Field) => "arg" in f && Boolean(f.arg);

type Nullable<F, T> = F extends { nullable: true } ? T | null : T;
type ValueOf<F> = Nullable<F, F extends { kind: "string" } ? string
  : F extends { kind: "number" | "integer" } ? number
  : F extends { kind: "boolean" } ? boolean
  : F extends { kind: "enum"; values: readonly (infer V)[] } ? V
  : F extends { kind: "list"; of: infer I } ? ValueOf<I>[]
  : F extends { kind: "list" } ? unknown[]
  : F extends { kind: "group"; fields: infer G } ? ValuesOf<G>
  : F extends { kind: "group" } ? Record<string, unknown>
  : F extends { kind: "one-of"; options: readonly (infer U)[] } ? ValueOf<U>
  : never>;
type OptionalKeys<F> = { [K in keyof F]: F[K] extends Opt & { optional: true } ? K : never }[keyof F];
type RequiredKeys<F> = Exclude<keyof F, OptionalKeys<F>>;
/** The value an action's fields describe, optional fields optional. */
export type ValuesOf<F> = { [K in RequiredKeys<F>]: ValueOf<F[K]> } & { [K in OptionalKeys<F>]?: ValueOf<F[K]> };
/** An action's input type: `InputOf<typeof addShoppingListItem>`. */
export type InputOf<A> = A extends Action<infer I, Fields> ? ValuesOf<I> : never;
/** An action's output type. */
export type OutputOf<A> = A extends Action<Fields, infer O> ? ValuesOf<O> : never;

/** One thing that can go wrong at an action, as the agent reads it: the Ouro AX census's `ErrorCard`. */
export interface ActionError {
  /** Lowercase words joined by - or _, such as `not-found`; the code the outcome carries. */
  code: string;
  means: string;
  fix: string;
}

/**
 * Why only the person does it, said to the agent, and how the person does it. One line each. `how` finishes the words
 * "Ask the person, who does it", so it starts in lower case: `with Pay in Account`.
 */
export interface PersonOnly {
  reason: string;
  how: string;
}

export interface ActionDef<I extends Fields = Fields, O extends Fields = Fields> {
  /** snake_case, such as `add_shopping_list_item`: the MCP and WebMCP tool name. Other names derive from it. */
  id: string;
  consent: Consent;
  /** The person's button text, and the App Intent's title. */
  label: string;
  /** The person's one sentence: the control's hint, the component AX summary. */
  description: string;
  /** The agent's description: the MCP and WebMCP description, the CLI summary. One line. */
  agent: string;
  /**
   * When an agent should pick this action over its neighbours, one line, such as "Pick this to add one thing the person
   * asked for; to change an item already there, use update_shopping_list_item." Its Ouro AX card's `when`, which the
   * in-turn tools projection (src/actions-tools.mts) requires on every action an agent may call. Besides actions.json,
   * the declaration itself, no other projection reads it.
   */
  when?: string;
  /**
   * What can go wrong when an agent calls it, as the agent reads it: each error's code (the outcome's code), what it
   * means and how to fix the call, one line each. Its Ouro AX card's `errors`. Besides actions.json, no other
   * projection reads it.
   */
  errors?: readonly ActionError[];
  /**
   * Only for `consequential`: the one question the person is asked before it acts, word for word on every surface that
   * asks (the confirm sheet, the A2UI and MCP Apps card, the App Intent's prompt). One line of at most 200 characters.
   * Left out, it is the `description`.
   */
  confirm?: string;
  input: I;
  output: O;
  /** Exactly when `consent` is `person-only`. */
  personOnly?: PersonOnly;
  /**
   * For a write or a person-only action, whether other people see its effect; it decides web's effect class. Default
   * "private". A write that reaches others is logged like a consequential one, with the agent's `--why` when it gives one, and
   * nobody is asked first.
   */
  reaches?: "private" | "others";
  /**
   * Only for `consequential` and `person-only`, the two that stop an agent: an https link to the page that shows whose
   * decision the stop is (a maintainer's decision, a platform's policy, the account owner's setting). The
   * `action.gate-source` claim fails one without it. Where it is nobody's decision, use a write that reaches others.
   */
  source?: string;
  /** The CLI words, such as `list add`; defaults to the id in kebab case. */
  cli?: string;
  /** The App Intent opens the app when it runs (`openAppWhenRun`), for an action whose point is to show a window. */
  opensApp?: boolean;
  /**
   * A write that removes or overwrites some of the person's own things, such as deleting a list item: MCP's
   * `destructiveHint`, so a client may ask before it runs. A consequential action is destructive already.
   */
  destructive?: true;
  /** Calling it again with the same input changes nothing more: MCP's `idempotentHint`, so a client may retry it. */
  idempotent?: true;
  /**
   * The input takes keys it doesn't name, and a schema with no required input has no `required` list: the input schema
   * an MCP server already serves for a tool moved onto the model. Declare it only to keep an existing tool's input exactly;
   * a new action keeps the closed schema, which rejects a key it doesn't name.
   */
  openInput?: true;
}

export interface Action<I extends Fields = Fields, O extends Fields = Fields> extends Readonly<ActionDef<I, O>> {
  readonly names: Names;
  readonly cliWords: string;
}

export interface ActionSet {
  /** The set's name, such as `shopping`; it names the generated files' contents. */
  readonly name: string;
  /** The CLI tool's name, which twins start with, such as `shop`. */
  readonly tool: string;
  readonly actions: readonly Action[];
}

/** The longest `confirm`, so a phone's prompt, an App Intent's dialog and a card's sheet all show it whole. */
export const CONFIRM_MAX = 200;

/**
 * The words a person meets for one action, which every surface takes from here and never writes for itself: `label` is
 * the name, `description` the person's sentence, `agent` the model's, and `confirm` the question before a consequential
 * action acts (the declared `confirm`, else the `description`; absent for any other consent). Person-facing surfaces
 * (the control, the confirm sheet, a card, the App Intent, a Windows App Action) show `label`, `description` and
 * `confirm`; model-facing ones (MCP, WebMCP, the CLI summary, an AppFunction's instruction) read `agent`, and carry
 * `confirm` too where the protocol has a place for it.
 */
export interface ActionText {
  label: string;
  description: string;
  agent: string;
  confirm?: string;
}

export function actionText(a: Pick<Action, "label" | "description" | "agent" | "consent" | "confirm">): ActionText {
  return { label: a.label, description: a.description, agent: a.agent, ...(a.consent === "consequential" ? { confirm: a.confirm ?? a.description } : {}) };
}

export interface Names {
  kebab: string;
  camel: string;
  pascal: string;
}

const ID = /^[a-z][a-z0-9]*(_[a-z0-9]+)*$/;
const FIELD_NAME = /^[a-z][a-zA-Z0-9]*$/;
const WIRE_NAME = /^[a-zA-Z][a-zA-Z0-9_]*$/;
/**
 * What an input field may not take: web's kit's own flags (`--json`, `--help`, `--why`, `--why-file`, `--dry-run`,
 * `--agent`, `--quiet`), which the field's flag would shadow (a field keeps its name and takes another with `flag`), and
 * the generated App Intent's own members (`input`, `perform`), which its `@Parameter` would clash with. Swift keywords
 * are escaped, so they are allowed.
 */
const KIT_FLAGS = Object.freeze(["json", "help", "why", "why-file", "dry-run", "agent", "quiet"]);
const INTENT_MEMBERS = Object.freeze(["input", "perform"]);
/** An enum value: lowercase words and digits, joined by -, _, /, . or : (`shopping-list`, `image/jpeg`, `notes:safe`). */
const ENUM_VALUE = /^[a-z][a-z0-9]*([-_/.:][a-z0-9]+)*$/;
/**
 * Ids web's `defineComponentAx` reserves for the person (its `RESERVED_PERSON_ONLY`), which only a person-only action may
 * take. Web also reads an id's meaning (`share-screen`, `mic-on`); its defineComponentAx and X-ray still apply that.
 */
const WEB_RESERVED_IDS = Object.freeze(["unmute", "camera", "camera_on", "share", "answer", "decline", "admit", "record"]);
/** A camelCase field name as web's kebab-case flag: `canEdit` is `can-edit`. */
const flagName = (field: string) => field.replace(/[A-Z]/g, (c) => `-${c.toLowerCase()}`);
const oneLine = (v: unknown): v is string => typeof v === "string" && v.trim() !== "" && !/[\r\n]/.test(v);

/** Whether a stop's `source` is one https address of a specific page, not a bare host and not a sentence. */
export function isGateSource(value: unknown): value is string {
  if (typeof value !== "string" || !value.startsWith("https://") || /\s/.test(value)) return false;
  const url = URL.parse(value);
  return url !== null && !url.username && !url.password && (url.pathname !== "/" || url.hash !== "");
}

// ---- Ouro HX's accessible-name rule (standard/hx/accessible-names.md). src/accessible-name.mts is its source, and
// ---- pnpm hx:names copies it into src/actions.mts, src/composed.mts, src/chat-choice.mts and src/ideas.mts byte for byte. Begin.

/** What can be wrong with an accessible name, in the order the rule checks it. */
export type NameProblem = "empty" | "not-one-line" | "no-letter-or-number" | "machine-id" | "visible-words-missing";

/** A machine id found in text: its kind, as Ouro check's `machine-id` rule names it, and the id. */
export interface MachineId {
  kind: "a GUID" | "a hex id" | "a token";
  id: string;
}

// A line break, a tab or another control character: a name is read as one line.
const NAME_BREAK = /[\p{Cc}\p{Zl}\p{Zp}]/u;
// A letter or a number, in any script: something a screen reader reads as a word and a person can say.
const NAME_SAYABLE = /[\p{L}\p{N}]/u;
// Web's machine-id detectors (Ouro check's `machine-id` rule), with \w written out so every kit's regex engine reads them alike.
const NAME_GUID = /(?<![A-Za-z0-9_-])[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(?![A-Za-z0-9_-])/i;
const NAME_HEX = /(?<![A-Za-z0-9_#])(?=[0-9a-f]*[0-9])(?=[0-9a-f]*[a-f])[0-9a-f]{7,}(?![A-Za-z0-9_])/i;
const NAME_TOKEN = /(?<![A-Za-z0-9_+/=-])[A-Za-z0-9+/_-]{20,}={0,2}(?![A-Za-z0-9_+/=-])/g;

/**
 * The first machine id in some text, or null (standard/hx/machine-ids.md): a GUID; a hex run of 7 or more characters
 * with a letter and a digit, such as a commit hash; or a token of 20 or more letters and digits that switches between
 * lowercase, uppercase and digits as a random string does. A colour (`#3b82f6`), a version, a path and a slug with a
 * word in it pass.
 */
export function machineIdIn(text: string): MachineId | null {
  const guid = NAME_GUID.exec(text);
  if (guid) return { kind: "a GUID", id: guid[0] };
  const hex = NAME_HEX.exec(text);
  if (hex) return { kind: "a hex id", id: hex[0] };
  for (const [t] of text.matchAll(NAME_TOKEN)) {
    if (!/[0-9]/.test(t) || !/[a-z]/.test(t) || !/[A-Z]/.test(t)) continue;
    if (t.includes("/") && !/[+=]/.test(t)) continue;
    if (/[-_]/.test(t) && t.split(/[-_]/).some((part) => /^[A-Za-z]{4,}$/.test(part))) continue;
    const kind = (c: string) => (/[0-9]/.test(c) ? 0 : /[a-z]/.test(c) ? 1 : /[A-Z]/.test(c) ? 2 : 3);
    let switches = 0;
    for (let i = 1; i < t.length; i++) if (kind(t.charAt(i)) !== kind(t.charAt(i - 1))) switches++;
    if (switches >= 6 && switches / t.length >= 0.3) return { kind: "a token", id: t };
  }
  return null;
}

/**
 * The words voice control listens for in some text, in order: W3C's label-in-name algorithm (ACT rule 2ee8b8), in the
 * order axe-core runs it, made to give the same words on every kit. A symbol (™, ©, an emoji) becomes a space first, so
 * it never turns into letters. Then the text is put in Unicode's NFKD form and lowercased, with ß read as ss, final ς
 * as σ and dotless ı as i, as axe-core's case folding reads them; words in round brackets are left out, as people don't
 * usually say them; and combining marks are dropped, so an accent, a point or a vowel sign doesn't change a word. A run
 * of letters that have case, and digits, is a word. A letter of a script without case (Chinese, Japanese, Thai, Hebrew,
 * Arabic) is a word by itself, since such a script may not put spaces between words, and anything else (a space, a
 * hyphen, an apostrophe) ends a word.
 */
export function nameWords(text: string): string[] {
  let folded = text.replace(/\p{S}/gu, " ").normalize("NFKD").toLowerCase();
  folded = folded.replace(/\u00df/g, "ss").replace(/\u03c2/g, "\u03c3").replace(/\u0131/g, "i");
  for (let before = ""; before !== folded; ) [before, folded] = [folded, folded.replace(/\([^()]*\)/g, " ")];
  const words: string[] = [];
  let word = "";
  for (const c of folded.replace(/\p{M}/gu, "")) {
    if (/[\p{Lu}\p{Ll}\p{Lt}\p{N}]/u.test(c)) word += c;
    else {
      if (word) words.push(word);
      word = "";
      if (/[\p{Lm}\p{Lo}]/u.test(c)) words.push(c);
    }
  }
  if (word) words.push(word);
  return words;
}

/** Whether `want` appears in `have` as a run of whole words, in its order; nothing to want is always there. */
function nameIncludes(have: readonly string[], want: readonly string[]): boolean {
  for (let i = 0; i + want.length <= have.length; i++) if (want.every((w, j) => have[i + j] === w)) return true;
  return false;
}

/**
 * Every way a name breaks the rule, in order; empty when it is well formed. `visible` is the words the control shows,
 * when it shows any: the name includes them, in their order, so a person using voice control can say what they see.
 * An empty name has only that problem.
 */
export function nameProblems(name: unknown, visible?: string): NameProblem[] {
  if (typeof name !== "string" || name.trim() === "") return ["empty"];
  const problems: NameProblem[] = [];
  if (NAME_BREAK.test(name)) problems.push("not-one-line");
  if (!NAME_SAYABLE.test(name)) problems.push("no-letter-or-number");
  if (machineIdIn(name)) problems.push("machine-id");
  if (visible !== undefined && !nameIncludes(nameWords(name), nameWords(visible))) problems.push("visible-words-missing");
  return problems;
}

/**
 * What is wrong with a name, as sentences a developer reads, each with its fix; undefined when it is well formed. It
 * reads after the name's own field: `label is empty, so a screen reader says only what kind of thing it is. Fix: …`.
 */
export function nameFault(name: unknown, visible?: string): string | undefined {
  const said = nameProblems(name, visible).map((p) => {
    if (p === "empty") return "is empty, so a screen reader says only what kind of thing it is. Fix: the words a person sees on it, or a few words saying what it does.";
    if (p === "not-one-line") return "breaks the line or holds a tab or another control character. Fix: one line of plain words.";
    if (p === "no-letter-or-number") return "holds no letter or number, so a screen reader reads out symbols and a person using voice control has nothing to say. Fix: words, such as \"Close\" for ×.";
    if (p === "machine-id") {
      const found = machineIdIn(String(name));
      return `holds ${found?.kind ?? "a machine id"}, ${JSON.stringify(found?.id ?? "")}, which no person can read or say (standard/hx/machine-ids.md). Fix: the thing's name, a title or plain words; keep the id in code.`;
    }
    return `leaves out ${JSON.stringify(visible)}, the words it shows, so voice control can't find it by what a person sees. Fix: include those words in their order, best at the start.`;
  });
  return said.length ? said.map((s, i) => (i ? `It also ${s}` : s)).join(" ") : undefined;
}

// ---- End of Ouro HX's accessible-name rule.

/** The names an id derives: `add_shopping_list_item` is `add-shopping-list-item`, `addShoppingListItem`, `AddShoppingListItem`. */
export function names(id: string): Names {
  const parts = id.split("_");
  const cap = (s: string) => s.charAt(0).toUpperCase() + s.slice(1);
  return { kebab: parts.join("-"), camel: parts[0] + parts.slice(1).map(cap).join(""), pascal: parts.map(cap).join("") };
}

/**
 * A field's default: the value it takes when left out. Refused where "left out" has no value to stand for (an output,
 * a required, structured, entity or protocol-only field) and where the value doesn't fit the field's type, values,
 * range, length, pattern or const.
 */
function checkDefault(at: string, f: Field, input: boolean): void {
  const v: unknown = f.default;
  if (!input) throw new Error(`${at}: default is for an input field, and an output has no value to leave out. Fix: drop default.`);
  if (isStructured(f)) throw new Error(`${at}: a ${f.kind} field takes no default, since its value is a whole list, object or shape. Fix: drop default.`);
  if (f.protocolOnly) throw new Error(`${at}: a protocol-only field takes no default, since the person's doors don't carry it. Fix: drop default, or drop protocolOnly.`);
  if ("entity" in f && f.entity !== undefined) throw new Error(`${at}: an entity takes no default, since the person picks it. Fix: drop default, or drop entity.`);
  if (!f.optional) throw new Error(`${at}: a default on a required field, which every call sends. Fix: make it optional: true, or drop the default.`);
  if (f.kind === "enum") {
    if (!(f.values as readonly unknown[]).includes(v)) throw new Error(`${at}: default ${JSON.stringify(v)} is not one of its values. Fix: one of ${f.values.map((x) => JSON.stringify(x)).join(", ")}, or drop default.`);
  } else if (f.kind === "string") {
    if (typeof v !== "string") throw new Error(`${at}: default ${JSON.stringify(v)} is not a string. Fix: a string, or drop default.`);
    if (f.maxLength !== undefined && [...v].length > f.maxLength) throw new Error(`${at}: default is ${[...v].length} characters, over maxLength ${f.maxLength}. Fix: a shorter default, or a larger maxLength.`);
    if (f.pattern !== undefined && !new RegExp(f.pattern, "u").test(v)) throw new Error(`${at}: default ${JSON.stringify(v)} doesn't match pattern ${f.pattern}. Fix: a default that matches, or drop pattern.`);
  } else if (f.kind === "boolean") {
    if (typeof v !== "boolean") throw new Error(`${at}: default ${JSON.stringify(v)} is not a boolean. Fix: true or false, or drop default.`);
    if (f.const !== undefined && v !== f.const) throw new Error(`${at}: default ${v} is not the one value const allows, true. Fix: default: true, or drop default.`);
  } else if (f.kind === "number" || f.kind === "integer") {
    const whole = f.kind === "integer";
    if (typeof v !== "number" || !Number.isFinite(v) || (whole && !Number.isInteger(v))) throw new Error(`${at}: default ${JSON.stringify(v)} is not ${whole ? "a whole number" : "a number"}. Fix: ${whole ? "a whole number" : "a number"} within min and max, or drop default.`);
    if (f.min !== undefined && v < f.min) throw new Error(`${at}: default ${v} is below min ${f.min}. Fix: a default of ${f.min} or more, or a lower min.`);
    if (f.exclusiveMinimum !== undefined && v <= f.exclusiveMinimum) throw new Error(`${at}: default ${v} is not more than exclusiveMinimum ${f.exclusiveMinimum}. Fix: a default above ${f.exclusiveMinimum}, or a lower exclusiveMinimum.`);
    if (f.max !== undefined && v > f.max) throw new Error(`${at}: default ${v} is above max ${f.max}. Fix: a default of ${f.max} or less, or a higher max.`);
  }
}

/** Checks one field, wherever it sits: `top` is an action's input or output field; otherwise it is inside a list, group or one-of. */
function checkField(at: string, f: Field, input: boolean, top: boolean): void {
  if (!KINDS.includes(f?.kind)) throw new Error(`${at}: has no kind. Fix: build it with field.string, field.number, field.integer, field.boolean, field.enum, field.list, field.group or field.oneOf.`);
  checkOptions(at, f, FIELD_OPTIONS);
  for (const [key, kinds] of Object.entries(KIND_OPTIONS)) {
    if ((f as unknown as Record<string, unknown>)[key] !== undefined && !kinds.includes(f.kind)) throw new Error(`${at}: ${key} is only for a ${kinds.join(" or ")} field, and this is ${f.kind === "integer" || f.kind === "enum" ? "an" : "a"} ${f.kind}. Fix: drop ${key}.`);
  }
  if (!oneLine(f.label)) throw new Error(`${at}: label is empty or more than one line. Fix: the person's word for it, such as "Quantity".`);
  // A field's label names its input on every door a person meets: the form, the App Intent's parameter, the confirm sheet.
  const fieldNameFault = nameFault(f.label);
  if (fieldNameFault) throw new Error(`${at}: label ${fieldNameFault}`);
  if (!oneLine(f.description)) throw new Error(`${at}: description is empty or more than one line. Fix: one sentence for the agent.`);
  if (f.wire !== undefined && !WIRE_NAME.test(f.wire)) throw new Error(`${at}: wire is not a JSON property name. Fix: letters, digits and underscores, starting with a letter, such as "has_instructions".`);
  if (!top) {
    for (const key of ["ask", "protocolOnly", "returned", "flag", "arg", "entity", "multiline", "shownAs"] as const) {
      if (key in f && (f as unknown as Record<string, unknown>)[key] !== undefined) throw new Error(`${at}: ${key} is for an action's own input or output field, not one inside a list, group or one-of. Fix: drop ${key}.`);
    }
  }
  if (f.ask !== undefined && (!input || !oneLine(f.ask))) throw new Error(`${at}: ask is the one-line question Siri asks for a missing input value. Fix: drop it from an output field, or write it in one line.`);
  if (f.protocolOnly !== undefined && (f.protocolOnly !== true || !input || ("arg" in f && f.arg))) throw new Error(`${at}: protocolOnly is for an input field that only programs send, never a CLI argument. Fix: protocolOnly: true without arg, or drop protocolOnly.`);
  if (top && input && isStructured(f) && !f.protocolOnly) throw new Error(`${at}: a ${f.kind} field is only for programs, since the App Intent and Reins can't take one. Fix: add protocolOnly: true, or split it into plain fields.`);
  if (!input && isStructured(f)) throw new Error(`${at}: an output field can't be a ${f.kind}. Fix: return it as a string field holding JSON.`);
  if (f.flag !== undefined && (!input || !/^[a-z][a-z0-9]*(-[a-z0-9]+)*$/.test(f.flag))) throw new Error(`${at}: flag is an input field's CLI flag name, in kebab case. Fix: such as flag: "plan-only".`);
  if (f.nullable !== undefined && (f.nullable !== true || !input || (top && !f.optional) || f.kind === "enum" || f.kind === "list" || f.kind === "group")) {
    throw new Error(`${at}: nullable is for an optional string, number, integer, boolean or one-of input field that a program clears with null. Fix: make it optional, or drop nullable.`);
  }
  if ("returned" in f && f.returned !== undefined) {
    if (input) throw new Error(`${at}: returned is only for an output field. Fix: drop returned.`);
    if (!["string", "number", "integer", "boolean"].includes(f.kind)) throw new Error(`${at}: returned must be a string, number, integer or boolean field, which Shortcuts can take. Fix: return a text field.`);
    if (f.optional) throw new Error(`${at}: returned must be required, so the intent always has a value to hand on. Fix: drop optional.`);
  }
  if (!input && f.kind === "enum") throw new Error(`${at}: an output field can't be an enum, since the Swift output has no type for it. Fix: return it as a string field and name its values in the description.`);
  if ("entity" in f && f.entity !== undefined) {
    if (f.kind !== "string" || !input) throw new Error(`${at}: entity is only for an input string field, whose value is the entity's id. Fix: drop entity.`);
    if (!/^[A-Z][A-Za-z0-9]*$/.test(f.entity)) throw new Error(`${at}: entity is not a Swift type name. Fix: the app's App Entity, such as "MarkdownDocumentEntity".`);
    if (f.protocolOnly) throw new Error(`${at}: entity is for the person's doors, and a protocol-only field isn't on them. Fix: drop entity or protocolOnly.`);
  }
  if ("multiline" in f && f.multiline !== undefined) {
    if (f.kind !== "string") throw new Error(`${at}: multiline is only for a string field. Fix: drop multiline.`);
    if (!input) throw new Error(`${at}: multiline is only for an input field. Fix: drop multiline.`);
    if (f.arg) throw new Error(`${at}: multiline can't be a positional arg, which is one word on the command line. Fix: drop arg or multiline.`);
    if (f.entity !== undefined) throw new Error(`${at}: multiline is for typed text, and an entity is picked. Fix: drop entity or multiline.`);
    if (f.protocolOnly) throw new Error(`${at}: multiline is for the person's doors, and a protocol-only field isn't on them. Fix: drop multiline or protocolOnly.`);
  }
  if (isArg(f) && (!input || (f.kind !== "string" && f.kind !== "enum"))) throw new Error(`${at}: arg is only for an input string or enum field, since a positional is one word on the command line. Fix: drop arg, or make it a string or enum.`);
  if (isArg(f) && f.nullable) throw new Error(`${at}: a positional arg can't be nullable, since a word can't be null. Fix: drop nullable, or drop arg.`);
  if (f.kind === "string") {
    if (f.maxLength !== undefined && !(Number.isInteger(f.maxLength) && f.maxLength > 0)) throw new Error(`${at}: maxLength is ${JSON.stringify(f.maxLength)}. Fix: a whole number above 0.`);
    if (f.pattern !== undefined) {
      try {
        new RegExp(f.pattern, "u");
      } catch {
        throw new Error(`${at}: pattern ${JSON.stringify(f.pattern)} is not a regular expression. Fix: write the expression's source, such as "^[a-z]+$".`);
      }
    }
    if (f.format !== undefined && !(STRING_FORMATS as readonly string[]).includes(f.format)) throw new Error(`${at}: format is ${JSON.stringify(f.format)}. Fix: one of ${STRING_FORMATS.join(", ")}, or leave it out.`);
  }
  if ("exclusiveMinimum" in f && f.exclusiveMinimum !== undefined) {
    const limit: unknown = f.exclusiveMinimum;
    if (f.kind !== "number" && f.kind !== "integer") throw new Error(`${at}: exclusiveMinimum is only for a number or integer field. Fix: drop exclusiveMinimum.`);
    if (typeof limit !== "number" || !Number.isFinite(limit) || (f.kind === "integer" && !Number.isSafeInteger(limit))) throw new Error(`${at}: exclusiveMinimum is ${JSON.stringify(limit)}. Fix: ${f.kind === "integer" ? "a whole number" : "a number"} the value must be more than, such as 0.`);
    if (f.min !== undefined) throw new Error(`${at}: has both min and exclusiveMinimum, two lower limits. Fix: min for "at least", or exclusiveMinimum for "more than".`);
    if (f.max !== undefined && (f.kind === "integer" ? Math.floor(f.max) : f.max) <= limit) throw new Error(`${at}: max ${f.max} leaves no value more than exclusiveMinimum ${limit}. Fix: a higher max, or a lower exclusiveMinimum.`);
  }
  if (f.kind === "boolean" && f.const !== undefined && f.const !== true) throw new Error(`${at}: const is ${JSON.stringify(f.const)}. Fix: const: true, for a confirmation a program must send, or leave it out.`);
  if (f.kind === "boolean" && f.const !== undefined && f.nullable) throw new Error(`${at}: a const field can't be nullable, since const: true takes only true. Fix: drop nullable.`);
  if (f.kind === "enum") {
    if (!Array.isArray(f.values) || f.values.length === 0 || !f.values.every((v) => ENUM_VALUE.test(v))) {
      throw new Error(`${at}: values is empty or not lowercase words. Fix: values: ["all", "unchecked"]; words may be joined by -, _, /, . or :, as in "image/jpeg" or "notes:safe".`);
    }
    // Only an action's own enum fields become Swift enums, so only they must keep their cases apart.
    const cases = new Map<string, string>();
    for (const v of top ? f.values : []) {
      const other = cases.get(caseName(v));
      if (other !== undefined) throw new Error(`${at}: values "${other}" and "${v}" are the same Swift case, ${caseName(v)}. Fix: drop or rename one.`);
      cases.set(caseName(v), v);
    }
  }
  if (f.default !== undefined) checkDefault(at, f, input);
  if (f.kind === "list" && f.of !== undefined) {
    if (f.of?.optional) throw new Error(`${at} item: an item can't be optional. Fix: drop optional from of.`);
    if (f.of?.default !== undefined) throw new Error(`${at} item: an item takes no default, since each value is sent. Fix: drop default from of.`);
    for (const bound of ["minItems", "maxItems"] as const) {
      const v = f[bound];
      if (v !== undefined && !(Number.isInteger(v) && v >= 0)) throw new Error(`${at}: ${bound} is ${JSON.stringify(v)}. Fix: a whole number of 0 or more.`);
    }
    if (f.minItems !== undefined && f.maxItems !== undefined && f.minItems > f.maxItems) throw new Error(`${at}: minItems ${f.minItems} is above maxItems ${f.maxItems}. Fix: make minItems no larger than maxItems.`);
    checkField(`${at} item`, f.of, input, false);
  }
  if (f.kind === "group" && f.fields !== undefined) checkFields(`${at}`, f.fields, input, false);
  if (f.kind === "one-of") {
    if (f.combinator !== undefined && f.combinator !== "oneOf" && f.combinator !== "anyOf") throw new Error(`${at}: combinator is not "oneOf" or "anyOf". Fix: combinator: "anyOf" when a value may match more than one option, else leave it out.`);
    if (!Array.isArray(f.options) || f.options.length < 2) throw new Error(`${at}: options needs two shapes or more. Fix: options: [field.integer({ ... }), field.enum({ ... })], or use the one field.`);
    // JSON Schema's oneOf takes a value that matches exactly one option, so no two options may take the same value.
    const shapes = new Map<string, number>();
    f.options.forEach((o, i) => {
      if (o?.optional) throw new Error(`${at} option ${i + 1}: an option can't be optional. Fix: drop optional from the option; make the one-of field optional instead.`);
      if (o?.nullable) throw new Error(`${at} option ${i + 1}: an option can't be nullable. Fix: make the one-of field nullable instead.`);
      if (o?.default !== undefined) throw new Error(`${at} option ${i + 1}: an option takes no default, since the value itself picks the option. Fix: drop default from the option.`);
      checkField(`${at} option ${i + 1}`, o, input, false);
      const shape = o?.kind === "enum" ? "string" : o?.kind === "integer" ? "number" : o?.kind;
      const other = shapes.get(shape);
      if (other !== undefined) throw new Error(`${at} options ${other + 1} and ${i + 1}: both can take the same ${shape} value, and a one-of takes a value that matches exactly one. Fix: keep one option per kind of value, counting an enum as a string and an integer as a number.`);
      shapes.set(shape, i);
    });
  }
}

function checkFields(where: string, fields: unknown, input: boolean, top = true): void {
  if (typeof fields !== "object" || fields === null || Array.isArray(fields)) throw new Error(`${where}: is not an object of fields. Fix: { <name>: field.string({ ... }) }, or {}.`);
  for (const [name, f] of Object.entries(fields as Record<string, Field>)) {
    const at = `${where} "${name}"`;
    if (!FIELD_NAME.test(name)) throw new Error(`${at}: a field name is camelCase letters and digits. Fix: rename it, such as "canEdit".`);
    if (top && input && INTENT_MEMBERS.includes(name)) throw new Error(`${at}: the name is taken by the App Intent's own members (${INTENT_MEMBERS.join(", ")}). Fix: rename it, such as "${name}Value".`);
    if (top && input && KIT_FLAGS.includes(f?.flag ?? flagName(name))) {
      throw new Error(`${at}: its CLI flag --${f?.flag ?? flagName(name)} is taken by web's kit, whose own flags are (${KIT_FLAGS.map((k) => `--${k}`).join(", ")}). Fix: rename it, such as "${name}Value", or keep the name and give it its own flag, such as flag: "${flagName(name)}-value".`);
    }
    if (top && "shownAs" in f && f.shownAs !== undefined) {
      const to = f.shownAs;
      const sibling = (fields as Record<string, Field>)[to];
      if (f.kind !== "string") throw new Error(`${at}: shownAs is only for a string field, the id. Fix: drop shownAs.`);
      if (!input) throw new Error(`${at}: shownAs is only for an input field. Fix: drop shownAs.`);
      if (to === name) throw new Error(`${at}: shownAs names the field itself. Fix: name the sibling that holds the person's word for it, such as "recipeTitle".`);
      if (typeof to !== "string" || !sibling) throw new Error(`${at}: shownAs ${JSON.stringify(to)} is not another input field. Fix: declare it beside this one, such as recipeTitle: field.string({ ..., optional: true }).`);
      if (sibling.kind !== "string" || !sibling.optional) throw new Error(`${at}: shownAs ${JSON.stringify(to)} must be an optional string input, so a call without a name still works. Fix: make "${to}" an optional string.`);
      if (sibling.protocolOnly) throw new Error(`${at}: shownAs ${JSON.stringify(to)} is protocolOnly, so the person's doors don't carry it. Fix: drop protocolOnly from "${to}".`);
      if ("shownAs" in sibling && sibling.shownAs !== undefined) throw new Error(`${at}: shownAs ${JSON.stringify(to)} is itself shown as another field, and a name has no name. Fix: drop shownAs from "${to}".`);
    }
    checkField(at, f, input, top);
  }
  const wires = new Map<string, string>();
  for (const [name, f] of Object.entries(fields as Record<string, Field>)) {
    const wire = f.wire ?? name;
    if (wires.has(wire)) throw new Error(`${where}: "${wires.get(wire)}" and "${name}" are both named "${wire}" on the wire. Fix: give one a different wire name.`);
    wires.set(wire, name);
  }
  if (top && !input) {
    const returned = Object.entries(fields as Record<string, Field>).filter(([, f]) => f.returned);
    if (returned.length > 1) throw new Error(`${where}: ${returned.map(([n]) => `"${n}"`).join(" and ")} are both returned, and only one output field can be returned. Fix: keep returned on the one Shortcuts should get.`);
  }
  if (top && input) {
    const flags = new Map<string, string>();
    let optionalArg: string | undefined;
    for (const [name, f] of Object.entries(fields as Record<string, Field>)) {
      if (isArg(f)) {
        if (!f.optional) {
          if (optionalArg !== undefined) throw new Error(`${where} "${name}": a required arg comes after the optional arg "${optionalArg}"; a positional can't be skipped. Fix: make "${name}" optional, or put it before "${optionalArg}".`);
        } else {
          optionalArg ??= name;
        }
      }
      const flag = f.flag ?? flagName(name);
      const other = flags.get(flag);
      if (other !== undefined) throw new Error(`${where}: "${other}" and "${name}" share the CLI flag --${flag}. Fix: give one its own flag.`);
      flags.set(flag, name);
    }
  }
}

const ERROR_CODE = /^[a-z][a-z0-9]*([-_][a-z0-9]+)*$/;

/** An action's errors: a list of unique codes, each with one-line means and fix; `person-only` is the refusal's own. */
function checkErrors(at: string, errors: unknown): void {
  if (errors === undefined) return;
  if (!Array.isArray(errors)) throw new Error(`${at}: errors is not a list. Fix: errors: [{ code, means, fix }].`);
  const seen = new Set<string>();
  for (const e of errors as Record<string, unknown>[]) {
    const code = e?.["code"];
    if (typeof code !== "string" || !ERROR_CODE.test(code)) throw new Error(`${at}: error code ${JSON.stringify(code)} is not lowercase words joined by - or _. Fix: such as "not-found".`);
    if (code === "person-only") throw new Error(`${at}: error code "person-only" is the person-only refusal's own, which core writes. Fix: another code, or consent "person-only".`);
    if (seen.has(code)) throw new Error(`${at}: error code "${code}" is listed twice. Fix: list each code once.`);
    seen.add(code);
    checkOptions(`${at}: error "${code}"`, e, ["code", "means", "fix"]);
    for (const key of ["means", "fix"]) if (!oneLine(e[key])) throw new Error(`${at}: error "${code}": ${key} is empty or more than one line. Fix: write it in one line.`);
  }
}

/** Declares one action and checks it; a problem throws one line with its fix. */
export function defineAction<const I extends Fields, const O extends Fields>(def: ActionDef<I, O>): Action<I, O> {
  const id = typeof def.id === "string" ? def.id : String(def.id);
  if (!ID.test(id)) throw new Error(`action ${JSON.stringify(id)}: the id is not snake_case. Fix: lowercase words joined by _, such as "add_shopping_list_item".`);
  const at = `action "${id}"`;
  checkOptions(at, def, ACTION_OPTIONS);
  if (!(CONSENTS as readonly string[]).includes(def.consent)) throw new Error(`${at}: consent is ${JSON.stringify(def.consent)}. Fix: one of ${CONSENTS.join(", ")}.`);
  for (const key of ["label", "description", "agent"] as const) {
    if (!oneLine(def[key])) throw new Error(`${at}: ${key} is empty or more than one line. Fix: write it in one line.`);
  }
  // The label is the name of every control built from the action (the button, the App Intent, the Windows App Action,
  // the AppFunction, the confirm sheet's title), so Ouro HX's accessible-name rule holds it before any is generated.
  const labelNameFault = nameFault(def.label);
  if (labelNameFault) throw new Error(`${at}: label ${labelNameFault}`);
  if (def.confirm !== undefined) {
    if (def.consent !== "consequential") throw new Error(`${at}: confirm is only for consent "consequential", the one that asks. Fix: drop confirm, or make the consent "consequential".`);
    if (!oneLine(def.confirm) || def.confirm.length > CONFIRM_MAX) throw new Error(`${at}: confirm is empty, more than one line or over ${CONFIRM_MAX} characters. Fix: ask the person in one short line.`);
  }
  if (def.consent === "person-only") {
    if (!def.personOnly || !oneLine(def.personOnly.reason) || !oneLine(def.personOnly.how)) {
      throw new Error(`${at}: a person-only action needs personOnly, its reason and how, one line each. Fix: how completes "who does it", such as "with Pay in Account".`);
    }
    checkOptions(`${at} personOnly`, def.personOnly, ["reason", "how"]);
    if (/^\p{Lu}/u.test(def.personOnly.how.trim())) throw new Error(`${at}: personOnly's how starts a new sentence, and the agent is told "Ask the person, who does it ${sentence(def.personOnly.how)}". Fix: finish those words, such as "with Pay in Account".`);
  } else {
    if (def.personOnly !== undefined) throw new Error(`${at}: personOnly is only for consent "person-only". Fix: drop personOnly, or make the consent "person-only".`);
    if (def.reaches !== undefined && def.consent !== "write") throw new Error(`${at}: reaches is only for consent "write" or "person-only"; a consequential action reaches others already and a read reaches nobody. Fix: drop reaches.`);
  }
  if (def.source !== undefined) {
    if (def.consent !== "consequential" && def.consent !== "person-only") throw new Error(`${at}: source is only for consent "consequential" or "person-only", the ones that stop an agent. Fix: drop source.`);
    if (!isGateSource(def.source)) throw new Error(`${at}: source is ${JSON.stringify(def.source)}, not a link to a page that shows whose decision the stop is. Fix: source: "https://<the page that shows it>", or make it a write.`);
  }
  if (def.consent !== "person-only" && WEB_RESERVED_IDS.includes(id)) throw new Error(`${at}: web reserves "${names(id).kebab}" for the person, so only a person-only action may use it. Fix: consent "person-only" with personOnly, or another id.`);
  if (def.reaches !== undefined && def.reaches !== "private" && def.reaches !== "others") throw new Error(`${at}: reaches is ${JSON.stringify(def.reaches)}. Fix: "private" or "others".`);
  if (def.cli !== undefined && !/^[a-z][a-z0-9-]*( [a-z][a-z0-9-]*)*$/.test(def.cli)) throw new Error(`${at}: cli is not lowercase words. Fix: such as "list add".`);
  if (def.opensApp !== undefined && typeof def.opensApp !== "boolean") throw new Error(`${at}: opensApp is ${JSON.stringify(def.opensApp)}. Fix: true or false.`);
  if (def.destructive !== undefined && (def.destructive !== true || def.consent !== "write")) {
    throw new Error(`${at}: destructive is for a write that removes or overwrites the person's own things; a consequential action is destructive already, a read changes nothing and no agent door offers a person-only one. Fix: destructive: true on a write, or drop it.`);
  }
  if (def.idempotent !== undefined && (def.idempotent !== true || (def.consent !== "write" && def.consent !== "consequential"))) {
    throw new Error(`${at}: idempotent is for a write or consequential action that changes nothing more when called again with the same input; a read is idempotent already. Fix: idempotent: true, or drop it.`);
  }
  if (def.when !== undefined && !oneLine(def.when)) throw new Error(`${at}: when is empty or more than one line. Fix: say in one line when an agent should pick it over its neighbours.`);
  checkErrors(at, def.errors);
  if (def.openInput !== undefined && def.openInput !== true) throw new Error(`${at}: openInput is ${JSON.stringify(def.openInput)}. Fix: true, or drop it.`);
  checkFields(`${at} input`, def.input, true);
  checkFields(`${at} output`, def.output, false);
  const n = names(id);
  return Object.freeze({ ...def, id, names: n, cliWords: def.cli ?? n.kebab });
}

/** The set an app generates from. Ids, CLI words and derived names must be unique, so no two surfaces collide. */
export function defineActions(name: string, actions: readonly Action[], options: { tool?: string } = {}): ActionSet {
  if (!/^[a-z][a-z0-9-]*$/.test(name)) throw new Error(`action set ${JSON.stringify(name)}: the set name is lowercase words joined by -. Fix: such as "shopping".`);
  checkOptions(`action set "${name}"`, options, ["tool"]);
  const tool = options.tool ?? name;
  if (!/^[a-z][a-z0-9-]*$/.test(tool)) throw new Error(`action set "${name}": tool is ${JSON.stringify(tool)}. Fix: the CLI's name, such as "shop".`);
  const seen = new Map<string, string>();
  for (const a of actions) {
    const keys: [string, string][] = [["id", a.id], ["kebab name", a.names.kebab], ["camel name", a.names.camel], ["Swift name", a.names.pascal], ["CLI words", a.cliWords]];
    for (const [field, f] of [...Object.entries(a.input), ...Object.entries(a.output)]) if (f.kind === "enum") keys.push(["Swift enum type", enumType(a, field)]);
    for (const [what, value] of keys) {
      const key = `${what}=${value}`;
      const other = seen.get(key);
      if (other === a.id) throw new Error(`action set "${name}": action "${a.id}" is used twice. Fix: list each action once.`);
      if (other !== undefined) throw new Error(`action set "${name}": actions "${other}" and "${a.id}" share the ${what} "${value}". Fix: rename one, or give it its own cli words.`);
    }
    for (const [what, value] of keys) seen.set(`${what}=${value}`, a.id);
  }
  return Object.freeze({ name, tool, actions: Object.freeze([...actions]) });
}

// ---------------------------------------------------------------------------------------------------------------
// Consent onto each surface, and the typed refusal
// ---------------------------------------------------------------------------------------------------------------

/** Web's effect class: consequential reaches others; a read is the person's own, and a write unless it reaches others. */
export function effectOf(a: Action): "private" | "others" {
  if (a.consent === "consequential") return "others";
  if (a.consent === "person-only" || a.consent === "write") return a.reaches ?? "private";
  return "private";
}

export interface McpAnnotations {
  readOnlyHint: boolean;
  destructiveHint: boolean;
  openWorldHint: boolean;
  idempotentHint?: true;
}

/**
 * MCP tool annotations: web's `effectAnnotations(effect, readOnly)`, with `destructiveHint` also on a write declared
 * `destructive`, and `idempotentHint` on an action declared `idempotent` (MCP's default for it is false).
 */
export function annotationsOf(a: Action): McpAnnotations {
  const others = effectOf(a) === "others";
  const out: McpAnnotations = { readOnlyHint: a.consent === "read", destructiveHint: others || a.destructive === true, openWorldHint: others };
  if (a.idempotent) out.idempotentHint = true;
  return out;
}

export interface Refusal {
  ax: "outcome/1";
  action: string;
  effect: "private";
  audience: { only: true; who: "only you" };
  target: null;
  state: "refused";
  summary: string;
  postcondition: { checked: false; holds: null; how: "not checked" };
  receipt: null;
  next: [];
  error: { code: "person-only"; exit: 2; thing: string; problem: string; fix: null; message: string };
}

const sentence = (text: string) => text.trim().replace(/[.\s]+$/, "");

/**
 * The answer every agent door gives a person-only action, in the shape web's CLI answers a person-only word under
 * `--json` (cli.ts: `outcome({ action, state: "refused", summary, error })` over `personOnlyError`): a refused outcome
 * whose error has code `person-only`, exit 2 (web's `usage`), the reason and how the person does it. `action` and
 * `error.thing` keep the command words, which identify it; the summary and message name it by its label, the words
 * on the person's button, because an agent relays them to a person, and on an App Action, MCP or A2UI door the
 * command words mean nothing to them.
 */
export function refusal(a: Action): Refusal {
  if (a.consent !== "person-only" || !a.personOnly) throw new Error(`action "${a.id}" is not person-only, so nothing refuses it. Fix: refuse only person-only actions.`);
  const thing = a.cliWords;
  const problem = `${sentence(a.personOnly.reason)}. Ask the person, who does it ${sentence(a.personOnly.how)}`;
  const message = `${a.label}: ${sentence(problem)}.`;
  return {
    ax: "outcome/1",
    action: thing,
    effect: "private",
    audience: { only: true, who: "only you" },
    target: null,
    state: "refused",
    summary: message,
    postcondition: { checked: false, holds: null, how: "not checked" },
    receipt: null,
    next: [],
    error: { code: "person-only", exit: 2, thing, problem, fix: null, message },
  };
}

// ---------------------------------------------------------------------------------------------------------------
// A call's door, and how a person's press arrived
// ---------------------------------------------------------------------------------------------------------------

/**
 * How a person's press reached a control:
 * - `pointer`: a mouse, trackpad, pen or finger on the control;
 * - `keyboard`: a key on the focused control, such as Enter or Space, or its keyboard shortcut;
 * - `assistive-technology`: an assistive technology's activate through the platform's accessibility API, such as a
 *   screen reader's, voice control's or a switch's (UI Automation's Invoke, NSAccessibility's press, Android's click
 *   action).
 *
 * Every origin runs the same operation with the same input: the handler never gets the origin, only the call's record
 * does (its audit entry and work event). An origin is a hint, not proof that a person acted: a program can move the
 * pointer, send keystrokes or drive the accessibility API, so nothing decides who acted, or what they may do, from it.
 * A kit that can't tell two origins apart records one of them, and its component spec's deviation says which.
 */
export const PRESS_ORIGINS = Object.freeze(["pointer", "keyboard", "assistive-technology"] as const);
export type PressOrigin = (typeof PRESS_ORIGINS)[number];

/**
 * The door a call came in by: `person` is the person's own press in the app; `agent` is any agent door (MCP, WebMCP,
 * the CLI, an App Intent, a Windows App Action, an Android AppFunction), which has no press and so no origin.
 */
export const CALL_DOORS = Object.freeze(["person", "agent"] as const);
export type CallDoor = (typeof CALL_DOORS)[number];

/** One call of an action as its record keeps it, beside the outcome: the action's id, its door, and a press's origin. */
export type ActionCall = { action: string; door: "person"; origin: PressOrigin } | { action: string; door: "agent"; origin: null };

/**
 * Every way `call` breaks ActionCall's rules, each with its fix; none when it keeps them. It reads only `action`,
 * `door` and `origin`, so an audit entry or another record that carries more passes too. An agent's call may leave
 * `origin` out, which means null.
 */
export function actionCallProblems(call: unknown): string[] {
  const shape = 'Fix: { action: "<id>", door: "person", origin: "pointer" }, or { action: "<id>", door: "agent", origin: null }.';
  if (typeof call !== "object" || call === null || Array.isArray(call)) return [`a call is ${JSON.stringify(call) ?? "undefined"}, not an object. ${shape}`];
  const c = call as Record<string, unknown>;
  const problems: string[] = [];
  if (typeof c["action"] !== "string" || !ID.test(c["action"])) problems.push(`action is ${JSON.stringify(c["action"]) ?? "missing"}. Fix: the action's snake_case id, such as "add_shopping_list_item".`);
  if (c["door"] === "person") {
    if (!(PRESS_ORIGINS as readonly unknown[]).includes(c["origin"])) problems.push(`a press at the person's door has origin ${JSON.stringify(c["origin"]) ?? "missing"}. Fix: one of ${PRESS_ORIGINS.join(", ")}, the one the kit saw.`);
  } else if (c["door"] === "agent") {
    if (c["origin"] !== undefined && c["origin"] !== null) problems.push(`an agent's call has origin ${JSON.stringify(c["origin"])}, and only a person's press has one. Fix: origin: null.`);
  } else problems.push(`door is ${JSON.stringify(c["door"]) ?? "missing"}. Fix: "person" for the person's own press, or "agent" for any agent door.`);
  return problems;
}

// ---------------------------------------------------------------------------------------------------------------
// JSON projections
// ---------------------------------------------------------------------------------------------------------------

type Json = null | boolean | number | string | Json[] | { [k: string]: Json };

/** The field's description as an agent reads it: long text says it may run over several lines. */
const describe = (f: Field) => (f.kind === "string" && f.multiline ? `${f.description} It may run over several lines.` : f.description);

function fieldSchema(f: Field): Record<string, Json> {
  if (f.kind === "one-of") {
    const anyOf = f.combinator === "anyOf";
    const options: Json[] = f.options.map((o) => (anyOf ? withoutDescriptions(fieldSchema(o)) : fieldSchema(o)));
    if (f.nullable) options.push({ type: "null" });
    return anyOf ? { anyOf: options, description: describe(f) } : { oneOf: options, description: describe(f) };
  }
  const type = f.kind === "enum" ? "string" : f.kind === "list" ? "array" : f.kind === "group" ? "object" : f.kind;
  const s: Record<string, Json> = { type: f.nullable ? [type, "null"] : type, description: describe(f) };
  if (f.kind === "enum") s["enum"] = [...f.values];
  if ((f.kind === "number" || f.kind === "integer") && f.min !== undefined) s["minimum"] = f.min;
  if ((f.kind === "number" || f.kind === "integer") && f.exclusiveMinimum !== undefined) s["exclusiveMinimum"] = f.exclusiveMinimum;
  if ((f.kind === "number" || f.kind === "integer") && f.max !== undefined) s["maximum"] = f.max;
  if (f.kind === "string" && f.maxLength !== undefined) s["maxLength"] = f.maxLength;
  if (f.kind === "string" && f.pattern !== undefined) s["pattern"] = f.pattern;
  if (f.kind === "string" && f.format !== undefined) s["format"] = f.format;
  if (f.kind === "boolean" && f.const !== undefined) s["const"] = f.const;
  if (f.default !== undefined) s["default"] = f.default;
  if (f.kind === "list" && f.of !== undefined) s["items"] = fieldSchema(f.of);
  if (f.kind === "list" && f.minItems !== undefined) s["minItems"] = f.minItems;
  if (f.kind === "list" && f.maxItems !== undefined) s["maxItems"] = f.maxItems;
  if (f.kind === "group" && f.fields !== undefined) Object.assign(s, objectSchema(f.fields));
  return s;
}

/** The JSON property a field has on the wire: its `wire` name, or its declaration name. */
const wireOf = (name: string, f: Field) => f.wire ?? name;

/** An anyOf option takes the one-of field's description, so its own (and its items') descriptions are left out. */
function withoutDescriptions(s: Json): Json {
  if (Array.isArray(s)) return s.map(withoutDescriptions);
  if (s === null || typeof s !== "object") return s;
  return Object.fromEntries(Object.entries(s).filter(([k, v]) => k !== "description" || typeof v !== "string").map(([k, v]) => [k, withoutDescriptions(v)]));
}

/** An open object leaves out `additionalProperties` and an empty `required`, as an MCP server already serves them. */
function objectSchema(fields: Fields, open = false): { type: "object"; properties: Record<string, Json>; required?: string[]; additionalProperties?: false } {
  const entries = Object.entries(fields);
  const required = entries.filter(([, f]) => !f.optional).map(([k, f]) => wireOf(k, f));
  return {
    type: "object",
    properties: Object.fromEntries(entries.map(([k, f]) => [wireOf(k, f), fieldSchema(f)])),
    ...(open && required.length === 0 ? {} : { required }),
    ...(open ? {} : { additionalProperties: false }),
  };
}

/** The input's JSON Schema, shared by MCP, WebMCP and the CLI's `help --json`. */
export const inputSchema = (a: Action) => objectSchema(a.input, a.openInput === true);

/** The output's JSON Schema. */
export const outputSchema = (a: Action) => objectSchema(a.output);

export interface CommandJson {
  name: string;
  summary: string;
  effect: "private" | "others";
  readOnly?: true;
  /**
   * Positional words, in order: a required one has `required: true`; an optional one omits it. An enum's values ride along,
   * and a default is typed JSON, as the field's type says.
   */
  args?: { name: string; description: string; required?: true; values?: string[]; default?: string | number | boolean }[];
  flags?: Record<string, Record<string, Json>>;
  output?: string;
}

function flagSpec(f: Field): Record<string, Json> {
  // A structured field comes in as one JSON string, which fromCli parses.
  if (isStructured(f)) return { type: "string", description: `${sentence(describe(f))}, as JSON.`, ...(f.optional ? {} : { required: true }) };
  const s: Record<string, Json> = { type: f.kind === "integer" ? "number" : f.kind, description: describe(f) };
  if (f.kind === "enum") s["values"] = [...f.values];
  if (f.kind === "number" || f.kind === "integer") {
    if (f.min !== undefined) s["min"] = f.min;
    if (f.exclusiveMinimum !== undefined) s["exclusiveMinimum"] = f.exclusiveMinimum;
    if (f.max !== undefined) s["max"] = f.max;
  }
  if (f.default !== undefined) s["default"] = f.default;
  if (!f.optional) s["required"] = true;
  return s;
}

/** The action as web's `defineCommand` definition, without `run`. A person-only action has none; it is a refusing word. */
export function toCommand(a: Action): CommandJson {
  if (a.consent === "person-only") throw new Error(`action "${a.id}" is person-only: it is a word the CLI refuses, not a command. Fix: use the commands file's personOnly.`);
  const cmd: CommandJson = { name: a.cliWords, summary: a.agent, effect: effectOf(a) };
  if (a.consent === "read") cmd.readOnly = true;
  const fields = Object.entries(a.input);
  const args = fields.filter(([, f]) => isArg(f)).map(([name, f]) => ({
    name,
    description: f.description,
    ...(f.optional ? {} : { required: true as const }),
    ...(f.kind === "enum" ? { values: [...f.values] } : {}),
    ...(f.default !== undefined ? { default: f.default } : {}),
  }));
  const flags = Object.fromEntries(fields.filter(([, f]) => !isArg(f)).map(([name, f]) => [f.flag ?? flagName(name), flagSpec(f)]));
  if (args.length) cmd.args = args;
  if (Object.keys(flags).length) cmd.flags = flags;
  const out = Object.keys(a.output);
  if (out.length) cmd.output = `{ ${out.join(", ")} }`;
  return cmd;
}

export interface McpTool {
  name: string;
  title: string;
  description: string;
  inputSchema: ReturnType<typeof objectSchema>;
  outputSchema?: ReturnType<typeof objectSchema>;
  annotations: McpAnnotations;
  /** A consequential action's confirm question, under `CONFIRM_META`; MCP has no field of its own for it. */
  _meta?: Record<string, string>;
}

/** The key under which an MCP tool's `_meta` carries the question the person is asked before it acts. */
export const CONFIRM_META = "ouro.bot/confirm";

/** The MCP tool. */
export function toMcpTool(a: Action): McpTool {
  const tool: McpTool = { name: a.id, title: a.label, description: a.agent, inputSchema: inputSchema(a), annotations: annotationsOf(a) };
  const confirm = actionText(a).confirm;
  if (confirm !== undefined) tool._meta = { [CONFIRM_META]: confirm };
  if (Object.keys(a.output).length) tool.outputSchema = outputSchema(a);
  return tool;
}

/** The WebMCP tool descriptor, for `registerTool`, with the hints WebMCP defines. */
export function toWebMcpTool(a: Action) {
  const confirm = actionText(a).confirm;
  return { name: a.id, title: a.label, description: a.agent, inputSchema: inputSchema(a), annotations: { readOnlyHint: a.consent === "read", consequentialHint: a.consent === "consequential" }, ...(confirm === undefined ? {} : { _meta: { [CONFIRM_META]: confirm } }) };
}

const header = (set: ActionSet) => ({ generator: GENERATOR, set: set.name });
const json = (v: unknown) => `${JSON.stringify(v, null, 2)}\n`;
const agentDoors = (set: ActionSet) => set.actions.filter((a) => a.consent !== "person-only");
const refusals = (set: ActionSet) => Object.fromEntries(set.actions.filter((a) => a.consent === "person-only").map((a) => [a.id, refusal(a)]));
const lit = (s: string) => JSON.stringify(s);

function twinOf(set: ActionSet, a: Action): string {
  // A word the person may leave out is bracketed, as web's usage line shows it: `[<name>]`, or `[<name>=<default>]` when
  // it has a default.
  const args = Object.entries(a.input).filter(([, f]) => isArg(f)).map(([name, f]) => (f.optional ? `[<${name}>${f.default === undefined ? "" : `=${f.default}`}]` : `<${name}>`));
  return [set.tool, a.cliWords, ...args].join(" ");
}

function renderWeb(set: ActionSet): string {
  const comment = `// Generated by ${GENERATOR} from the "${set.name}" action set. Don't edit; run generate.`;
  const ax = set.actions.map((a) => {
    const side = a.consent === "person-only" ? `personOnly: ${lit(a.personOnly!.reason)}` : "agent: true";
    return `    { id: ${lit(a.names.kebab)}, summary: ${lit(a.description)}, effect: ${lit(effectOf(a))}, ${side} },`;
  });
  const twins = agentDoors(set).map((a) => `    ${lit(a.names.kebab)}: ${lit(twinOf(set, a))},`);
  const refuse = set.actions.filter((a) => a.consent === "person-only").map((a) => `    ${lit(a.names.kebab)}: ${lit(`${set.tool} ${a.cliWords}`)},`);
  const cliInput = agentDoors(set).flatMap((a) => {
    const renames = Object.entries(a.input).filter(([n, f]) => (f.flag ?? flagName(n)) !== n).map(([n, f]) => `${lit(f.flag ?? flagName(n))}: ${lit(n)}`);
    return renames.length ? [`  ${lit(a.names.kebab)}: { ${renames.join(", ")} },`] : [];
  });
  const cliJson = agentDoors(set).flatMap((a) => {
    const structured = Object.entries(a.input).filter(([, f]) => isStructured(f)).map(([n]) => lit(n));
    return structured.length ? [`  ${lit(a.names.kebab)}: [${structured.join(", ")}],`] : [];
  });
  const controls = set.actions.map((a) =>
    `  ${lit(a.names.kebab)}: { label: ${lit(a.label)}, description: ${lit(a.description)}, consent: ${lit(a.consent)},${actionText(a).confirm === undefined ? "" : ` confirm: ${lit(actionText(a).confirm!)},`} props: { "data-ax-action": ${lit(a.names.kebab)} } },`,
  );
  return [
    comment,
    "//",
    "// componentAx goes into web's defineComponentAx as a component's actions; twins goes into bindAx; spread a",
    "// control's props on the control that takes the action, so web's expectAxRendered finds it.",
    `export const generated = ${JSON.stringify(header(set))} as const;`,
    "",
    "export const componentAx = {",
    "  actions: [",
    ...ax,
    "  ],",
    "} as const;",
    "",
    "export const twins = {",
    "  actions: {",
    ...twins,
    "  },",
    "  refuseAs: {",
    ...refuse,
    "  },",
    "} as const;",
    "",
    "export const controls = {",
    ...controls,
    "} as const;",
    "",
    "// Web's CLI hands run() its flags by name, which are kebab-case (--can-edit); every other door uses the field's",
    "// name (canEdit). fromCli renames them, so a command's run() calls the same handler as MCP, WebMCP and Apple.",
    "export const cliInput: Readonly<Record<string, Readonly<Record<string, string>>>> = {",
    ...cliInput,
    "};",
    "",
    "// A list, group or one-of field comes in on the CLI as one JSON string; fromCli parses it.",
    "export const cliJson: Readonly<Record<string, readonly string[]>> = {",
    ...cliJson,
    "};",
    "",
    "export function fromCli(action: keyof typeof twins.actions, input: Readonly<Record<string, unknown>>): Record<string, unknown> {",
    "  const rename = cliInput[action] ?? {};",
    "  const json = cliJson[action] ?? [];",
    "  return Object.fromEntries(Object.entries(input).map(([key, value]) => {",
    "    const name = rename[key] ?? key;",
    "    return [name, json.includes(name) && typeof value === \"string\" ? JSON.parse(value) : value];",
    "  }));",
    "}",
    "",
  ].join("\n");
}

// ---------------------------------------------------------------------------------------------------------------
// Swift projections: App Intents, the person's button, Reins
// ---------------------------------------------------------------------------------------------------------------

const swiftLit = (s: string) => `"${s.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}"`;
const SWIFT_KEYWORDS = new Set(["as", "break", "case", "catch", "class", "continue", "default", "defer", "do", "else", "enum", "extension", "fallthrough", "false", "for", "func", "guard", "if", "import", "in", "init", "inout", "internal", "is", "let", "nil", "operator", "private", "protocol", "public", "repeat", "rethrows", "return", "self", "Self", "static", "struct", "subscript", "super", "switch", "throw", "throws", "true", "try", "typealias", "var", "where", "while"]);
const swiftId = (name: string) => (SWIFT_KEYWORDS.has(name) ? `\`${name}\`` : name);
const caseName = (v: string) => swiftId(names(v.replace(/[-/.:]/g, "_").replace(/_+/g, "_")).camel);
const enumType = (a: Action, field: string) => `${a.names.pascal}${field.charAt(0).toUpperCase()}${field.slice(1)}Value`;

/** Optional in Swift: an optional field, or a protocol-only one, which the person's doors leave nil. */
const swiftOptional = (f: Field) => f.optional === true || f.protocolOnly === true;

function swiftType(a: Action, name: string, f: Field): string {
  const base = f.kind === "string" ? "String" : f.kind === "number" ? "Double" : f.kind === "integer" ? "Int" : f.kind === "boolean" ? "Bool" : enumType(a, name);
  return swiftOptional(f) ? `${base}?` : base;
}

/** The input fields the person's doors (the App Intent and Reins) carry: every one but the protocol-only fields. */
const personFields = (a: Action) => Object.entries(a.input).filter(([, f]) => !f.protocolOnly);

function swiftStruct(a: Action, typeName: string, fields: Fields): string[] {
  // A list, group or one-of field is protocol-only, and Swift never sends it, so the Swift input leaves it out.
  const entries = Object.entries(fields).filter(([, f]) => !isStructured(f));
  const lines = [`public struct ${typeName}: Codable, Sendable, Hashable {`];
  for (const [n, f] of entries) lines.push(`    public var ${swiftId(n)}: ${swiftType(a, n, f)}`);
  const params = entries.map(([n, f]) => `${swiftId(n)}: ${swiftType(a, n, f)}${swiftOptional(f) ? " = nil" : ""}`).join(", ");
  lines.push(`    public init(${params}) {`);
  for (const [n] of entries) lines.push(`        self.${n} = ${swiftId(n)}`);
  lines.push("    }", "}");
  return lines;
}

function swiftEnums(a: Action, intent: boolean): string[] {
  const out: string[] = [];
  for (const [n, f] of Object.entries(a.input)) {
    if (f.kind !== "enum") continue;
    const t = enumType(a, n);
    out.push(`public enum ${t}: String, Codable, Sendable, Hashable, CaseIterable${intent ? ", AppEnum" : ""} {`);
    for (const v of f.values) out.push(`    case ${caseName(v)} = ${swiftLit(v)}`);
    if (intent) {
      out.push(`    public static let typeDisplayRepresentation: TypeDisplayRepresentation = ${swiftLit(f.label)}`);
      out.push(`    public static let caseDisplayRepresentations: [${t}: DisplayRepresentation] = [`);
      for (const v of f.values) out.push(`        .${caseName(v)}: ${swiftLit(v)},`);
      out.push("    ]");
    }
    out.push("}", "");
  }
  return out;
}

/** The checks the Swift input must pass before the handler runs: one per field with an exclusiveMinimum. */
const swiftLimits = (a: Action) =>
  Object.entries(a.input).flatMap(([n, f]) => ((f.kind === "number" || f.kind === "integer") && f.exclusiveMinimum !== undefined ? [{ n, f, limit: String(f.exclusiveMinimum) }] : []));

function renderSwift(set: ActionSet): string {
  const L: string[] = [
    `// Generated by ${GENERATOR} from the "${set.name}" action set. Don't edit; run generate.`,
    "//",
    "// Each action has an Input and an Output, a handler the app sets once at launch (`<Action>Action.perform`), and a",
    "// SwiftUI button. The button is the person's door: a pointer, the keyboard and assistive technology each press it",
    "// through `<Action>Action.press(_:origin:)`, which runs the handler with the input alone and tells",
    "// `OuroActions.called` the door and the press's origin. An agent door gets an App Intent, for Siri and Shortcuts,",
    "// whose perform() runs the same handler through the agent's door; Reins calls it too. A person-only action gets no",
    "// App Intent, so no agent can reach it, and OuroActions.refusal(for:) answers a bridge that asks for it.",
    "import AppIntents",
    "import SwiftUI",
    "#if os(macOS)",
    "import AppKit",
    "#endif",
    "",
    "public enum OuroActionConsent: String, Sendable {",
    '    case read, write, consequential, personOnly = "person-only"',
    "}",
    "",
    "/// How a person's press reached the button: a pointer (a click or a tap), the keyboard (a key on the focused button)",
    "/// or assistive technology (an activate through the accessibility API, such as VoiceOver's). A hint, not proof that",
    "/// a person acted: a program can post events or drive the accessibility API.",
    "public enum OuroPressOrigin: String, Codable, Sendable, Hashable, CaseIterable {",
    "    case pointer, keyboard",
    '    case assistiveTechnology = "assistive-technology"',
    "",
    "    /// The origin of a Button's action as it runs: on macOS the keyboard when a key press ran it, else a pointer.",
    "    /// Other platforms don't say, so there it is a pointer. The button's accessibility action records assistive",
    "    /// technology's activate itself.",
    "    @MainActor public static func ofButtonAction() -> OuroPressOrigin {",
    "        #if os(macOS)",
    "        return NSApp?.currentEvent?.type == .keyDown ? .keyboard : .pointer",
    "        #else",
    "        return .pointer",
    "        #endif",
    "    }",
    "}",
    "",
    "/// The door a call came in by: the person's own press, with how it arrived, or an agent's (an App Intent, which",
    "/// Siri, Shortcuts and widgets run).",
    "public enum OuroActionDoor: Sendable, Hashable {",
    "    case person(OuroPressOrigin)",
    "    case agent",
    "}",
    "",
    "/// One call of an action, as the app's audit entry and work event record it: the action's id and its door.",
    "public struct OuroActionCall: Sendable, Hashable {",
    "    public let action: String",
    "    public let door: OuroActionDoor",
    "",
    "    public init(action: String, door: OuroActionDoor) {",
    "        self.action = action",
    "        self.door = door",
    "    }",
    "",
    "    /// How a person's press arrived; nil for an agent's call.",
    "    public var origin: OuroPressOrigin? {",
    "        guard case .person(let origin) = door else { return nil }",
    "        return origin",
    "    }",
    "}",
    "",
    "/// The typed refusal of a person-only action: the error fields of web's refused outcome (code, exit, thing,",
    "/// problem, message), plus the declaration's reason and how the person does it.",
    "public struct OuroActionRefusal: Error, Sendable, Equatable {",
    '    public let code = "person-only"',
    "    public let exit = 2",
    "    public let thing: String",
    "    public let problem: String",
    "    public let message: String",
    "    public let reason: String",
    "    public let how: String",
    "}",
    "",
    "/// An action ran before the app set its handler.",
    "public struct OuroActionNotBound: Error, Sendable, Equatable {",
    "    public let action: String",
    "}",
    "",
    // Only a set that declares such a limit gets the type, so no other app's file changes.
    ...(set.actions.some((a) => swiftLimits(a).length)
      ? [
          "/// An input value outside its field's declared limit, refused before the handler runs. Siri and Shortcuts show",
          "/// the person `message`.",
          "public struct OuroActionOutOfRange: Error, Sendable, Equatable, CustomLocalizedStringResourceConvertible {",
          "    public let action: String",
          "    public let field: String",
          "    public let message: String",
          "",
          '    public var localizedStringResource: LocalizedStringResource { "\\(message)" }',
          "}",
          "",
        ]
      : []),
    `/// The "${set.name}" action set.`,
    "public enum OuroActions {",
    "    public static let consent: [String: OuroActionConsent] = [",
    ...set.actions.map((a) => `        ${swiftLit(a.id)}: .${a.consent === "person-only" ? "personOnly" : a.consent},`),
    "    ]",
    "",
    "    /// Told of each call through a door once its handler has run: the call (the action, its door and a press's",
    "    /// origin) and the handler's error, nil when it succeeded. The app writes them into its audit entry and work event.",
    "    /// The handler never sees the door or the origin, so every door and origin runs the same operation.",
    "    @MainActor public static var called: (@MainActor @Sendable (OuroActionCall, (any Error)?) -> Void)?",
    "",
    "    /// The refusal for a person-only action, by its id, kebab or camel name; nil for any other action.",
    "    public static func refusal(for action: String) -> OuroActionRefusal? {",
    "        switch action {",
  ];
  for (const a of set.actions.filter((x) => x.consent === "person-only")) {
    L.push(`        case ${swiftLit(a.id)}, ${swiftLit(a.names.kebab)}, ${swiftLit(a.names.camel)}:`);
    const r = refusal(a).error;
    L.push(`            return OuroActionRefusal(thing: ${swiftLit(r.thing)}, problem: ${swiftLit(r.problem)}, message: ${swiftLit(r.message)}, reason: ${swiftLit(a.personOnly!.reason)}, how: ${swiftLit(a.personOnly!.how)})`);
  }
  L.push("        default:", "            return nil", "        }", "    }", "}", "");

  for (const a of set.actions) {
    const P = a.names.pascal;
    const agentDoor = a.consent !== "person-only";
    const limits = swiftLimits(a);
    L.push(`// MARK: ${a.id} (${a.consent})`, "");
    L.push(...swiftEnums(a, agentDoor));
    L.push(...swiftStruct(a, `${P}Input`, a.input), "");
    L.push(...swiftStruct(a, `${P}Output`, a.output), "");
    L.push(`/// ${a.label}: ${a.description}`);
    L.push("@MainActor", `public enum ${P}Action {`);
    L.push(`    public static let id = ${swiftLit(a.id)}`);
    L.push(`    /// The app's handler; every door calls it, with the input alone.`);
    L.push(`    public static var perform: (@MainActor @Sendable (${P}Input) async throws -> ${P}Output)?`);
    if (agentDoor && a.consent === "consequential") {
      L.push(`    /// The question the person is asked, the declaration's confirm: the same words as the confirm sheet and the card.`);
      L.push(`    public static let confirmation: LocalizedStringResource = ${swiftLit(actionText(a).confirm!)}`);
      L.push("    /// How the intent asks the person before it acts. Unset, it asks `confirmation`. A test sets it: return to");
      L.push("    /// confirm, or throw to cancel, and the handler never runs. The app can also set it to ask in its own way.");
      L.push(`    public static var confirm: (@MainActor @Sendable (${P}Input) async throws -> Void)?`);
    }
    L.push("    /// Called with the error when the person's press fails, since a button has nowhere to show it.", "    public static var failed: (@MainActor @Sendable (any Error) -> Void)?");
    if (agentDoor) {
      L.push("    /// What Siri and Shortcuts say when the App Intent finishes or fails: the result in words, or an error turned into");
      L.push("    /// words (rethrow to let the system show it). Unset, the intent says \"Done.\" and a failure throws.");
      L.push(`    public static var dialog: (@MainActor @Sendable (${P}Input, Result<${P}Output, any Error>) async throws -> IntentDialog)?`);
    }
    L.push("");
    L.push("    /// The person's door: their press, by any origin. It runs the handler with the input alone, so a pointer, the");
    L.push("    /// keyboard and assistive technology make the same call; only the origin OuroActions.called hears differs.");
    L.push(`    public static func press(_ input: ${P}Input, origin: OuroPressOrigin) async throws -> ${P}Output {`);
    L.push("        try await run(input, door: .person(origin))", "    }", "");
    L.push("    /// Runs the handler for a call through `door`, then tells OuroActions.called the call and the handler's error.");
    L.push(`    public static func run(_ input: ${P}Input, door: OuroActionDoor) async throws -> ${P}Output {`);
    L.push("        let call = OuroActionCall(action: id, door: door)");
    L.push("        do {", "            let output = try await run(input)", "            OuroActions.called?(call, nil)", "            return output");
    L.push("        } catch {", "            OuroActions.called?(call, error)", "            throw error", "        }", "    }", "");
    L.push("    /// The handler alone, with no door and no record: what Reins, the test door, calls.");
    L.push(`    public static func run(_ input: ${P}Input) async throws -> ${P}Output {`);
    L.push(`        guard let perform else { throw OuroActionNotBound(action: id) }`);
    if (limits.length) L.push("        try check(input)");
    L.push("        return try await perform(input)", "    }");
    if (limits.length) {
      L.push("", "    /// Throws OuroActionOutOfRange for a value outside its field's declared limit. A value left out passes.");
      L.push(`    public static func check(_ input: ${P}Input) throws {`);
      for (const { n, f, limit } of limits) {
        const refuse = `throw OuroActionOutOfRange(action: id, field: ${swiftLit(n)}, message: ${swiftLit(`${f.label} must be more than ${limit}.`)})`;
        L.push(swiftOptional(f) ? `        if let value = input.${swiftId(n)}, !(value > ${limit}) {` : `        if !(input.${swiftId(n)} > ${limit}) {`, `            ${refuse}`, "        }");
      }
      L.push("    }");
    }
    L.push("}", "");
    const fields = personFields(a);
    if (agentDoor) {
      L.push(`public struct ${P}Intent: AppIntent {`);
      L.push(`    public static let title: LocalizedStringResource = ${swiftLit(a.label)}`);
      L.push(`    public static let description = IntentDescription(${swiftLit(a.description)})`, "");
      if (a.opensApp) L.push("    public static let openAppWhenRun = true", "");
      const entityOf = (f: Field) => (f.kind === "string" ? f.entity : undefined);
      for (const [n, f] of fields) {
        const entity = entityOf(f);
        const ask = f.ask !== undefined ? `, requestValueDialog: ${swiftLit(f.ask)}` : "";
        const multiline = f.kind === "string" && f.multiline ? ", inputOptions: String.IntentInputOptions(multiline: true)" : "";
        L.push(`    @Parameter(title: ${swiftLit(f.label)}, description: ${swiftLit(describe(f))}${ask}${multiline})`);
        L.push(`    public var ${swiftId(n)}: ${entity ? `${entity}${f.optional ? "?" : ""}` : swiftType(a, n, f)}`);
      }
      if (fields.length) L.push("");
      L.push("    public init() {}", "");
      L.push(`    public init(_ input: ${P}Input) {`, "        self.init()");
      for (const [n, f] of fields) {
        const entity = entityOf(f);
        L.push(entity
          ? `        self.${n} = ${f.optional ? `input.${swiftId(n)}.map { ${entity}(id: $0) }` : `${entity}(id: input.${swiftId(n)})`}`
          : `        self.${n} = input.${swiftId(n)}`);
      }
      L.push("    }", "");
      L.push(`    public var input: ${P}Input {`, `        ${P}Input(${fields.map(([n, f]) => `${swiftId(n)}: ${swiftId(n)}${entityOf(f) ? `${f.optional ? "?" : ""}.id` : ""}`).join(", ")})`, "    }", "");
      const returned = Object.entries(a.output).find(([, f]) => f.returned);
      const returns = ["IntentResult", ...(returned ? [`ReturnsValue<${swiftType(a, returned[0], returned[1])}>`] : []), "ProvidesDialog"].join(" & ");
      L.push("    @MainActor", `    public func perform() async throws -> some ${returns} {`);
      if (a.consent === "consequential") {
        // Xcode 27.2's SDKs deprecate requestConfirmation(result:) on every version, and its replacement,
        // requestConfirmation(dialog:), starts at iOS 18, macOS 15, watchOS 11, tvOS 18 and visionOS 2 (#214). Swift
        // doesn't warn about an #available else that can't run at the app's deployment target, so from those versions
        // the file builds with no warning. Below them, the else warns once. scripts/apple-check.sh builds both.
        const question = `IntentDialog(${P}Action.confirmation)`;
        if (limits.length) L.push("        // Refused before the person is asked, since a yes couldn't run it.", `        try ${P}Action.check(self.input)`);
        L.push(
          "        // Consequential: the person says yes before it acts.",
          `        if let confirm = ${P}Action.confirm {`,
          "            try await confirm(self.input)",
          "        } else if #available(iOS 18.0, macOS 15.0, watchOS 11.0, tvOS 18.0, visionOS 2.0, *) {",
          `            try await requestConfirmation(dialog: ${question})`,
          "        } else {",
          "            // Before iOS 18 and macOS 15, every form that asks in the app's words is deprecated (Xcode 27.2), so an",
          "            // app that supports those systems gets this one warning.",
          `            try await requestConfirmation(result: .result(dialog: ${question}))`,
          "        }",
        );
      }
      L.push("        let input = self.input", `        let result: Result<${P}Output, any Error>`);
      L.push(`        do { result = .success(try await ${P}Action.run(input, door: .agent)) } catch { result = .failure(error) }`);
      if (returned) {
        // A failure still throws: there is no value to hand on, and the dialog may rethrow a better error first.
        L.push(`        let said: IntentDialog = try await ${P}Action.dialog?(input, result) ?? "Done."`);
        L.push(`        return .result(value: try result.get().${swiftId(returned[0])}, dialog: said)`);
      } else {
        L.push(`        if let dialog = ${P}Action.dialog { return .result(dialog: try await dialog(input, result)) }`);
        L.push("        _ = try result.get()", '        return .result(dialog: "Done.")');
      }
      L.push("    }", "}", "");
    }
    L.push(`/// The control for ${a.id}: the person's door. A pointer, the keyboard and assistive technology each press it,`);
    L.push(`/// and every press calls ${P}Action.press with the same input.${agentDoor ? ` Siri and Shortcuts run ${P}Intent.` : " No agent may start it."}`);
    L.push("@available(iOS 17.0, macOS 14.0, watchOS 10.0, tvOS 17.0, *)");
    L.push(`public struct ${P}Button<Label: View>: View {`);
    L.push(`    public let input: ${P}Input`, "    let label: Label", "");
    L.push(`    public init(_ input: ${P}Input, @ViewBuilder label: () -> Label) {`, "        self.input = input", "        self.label = label()", "    }", "");
    L.push("    public var body: some View {");
    L.push("        Button {", "            let origin = OuroPressOrigin.ofButtonAction()", "            Task { await press(origin) }", "        } label: {", "            label", "        }");
    L.push("        .accessibilityAction { Task { await press(.assistiveTechnology) } }");
    L.push(`        .accessibilityHint(Text(verbatim: ${swiftLit(a.description)}))`, "    }", "");
    L.push(`    /// One press, from any origin, with this button's input. A failure goes to ${P}Action.failed.`);
    L.push("    public func press(_ origin: OuroPressOrigin) async {");
    L.push(`        do { _ = try await ${P}Action.press(input, origin: origin) } catch { ${P}Action.failed?(error) }`, "    }", "}", "");
    L.push("@available(iOS 17.0, macOS 14.0, watchOS 10.0, tvOS 17.0, *)");
    L.push(`extension ${P}Button where Label == Text {`);
    L.push(`    public init(_ input: ${P}Input) {`, `        self.init(input) { Text(verbatim: ${swiftLit(a.label)}) }`, "    }", "}", "");
  }
  return `${L.join("\n").replace(/\n+$/, "")}\n`;
}

function reinsSchema(a: Action, f: Field): string {
  if (f.kind === "enum") return `.oneOf([${f.values.map(swiftLit).join(", ")}])`;
  return f.kind === "boolean" ? ".boolean" : `.${f.kind}`;
}

function renderReins(set: ActionSet): string {
  const L: string[] = [
    `// Generated by ${GENERATOR} from the "${set.name}" action set. Don't edit; run generate.`,
    "//",
    "// Reins actions from the same declarations: each calls the handler a press and an App Intent call. Reins is the",
    "// test door that stands in for the person's finger, so person-only actions are here too, and it calls the handler",
    "// alone, with no door, origin or record.",
    "import OuroReins",
    "",
  ];
  for (const a of set.actions) {
    const P = a.names.pascal;
    const fields = personFields(a);
    const props = fields.map(([n, f]) => `${swiftLit(n)}: ${reinsSchema(a, f)}`).join(", ");
    const required = fields.filter(([, f]) => !f.optional).map(([n]) => swiftLit(n)).join(", ");
    L.push(`extension ${P}Input: ReinsInput {`);
    L.push(`    public static var reinsSchema: ReinsSchema { .object(properties: [${props || ":"}], required: [${required}]) }`, "}", "");
  }
  L.push("extension ReinsAction {");
  for (const a of set.actions) {
    const P = a.names.pascal;
    L.push(`    /// ${a.label}: ${a.description}`);
    L.push(`    public static func ${a.names.camel}() -> ReinsAction {`);
    L.push(`        ReinsAction(${swiftLit(a.names.camel)}, ${swiftLit(a.label)}, input: ${P}Input.self) { input in _ = try await ${P}Action.run(input) }`);
    L.push("    }", "");
  }
  L[L.length - 1] = "}";
  return `${L.join("\n")}\n`;
}

// ---------------------------------------------------------------------------------------------------------------
// Every projection, the drift check and the live comparison
// ---------------------------------------------------------------------------------------------------------------

/** Every file generate writes, by name. Deterministic: the same set renders the same bytes. */
export function renderActions(set: ActionSet): Map<string, string> {
  const files = new Map<string, string>();
  files.set("actions.json", json({ ...header(set), tool: set.tool, actions: set.actions.map(({ names: _n, cliWords: _c, ...def }) => def) }));
  files.set("commands.json", json({ ...header(set), tool: set.tool, commands: agentDoors(set).map(toCommand), personOnly: Object.fromEntries(set.actions.filter((a) => a.consent === "person-only").map((a) => [a.cliWords, { reason: a.personOnly!.reason, how: a.personOnly!.how, ...(a.source !== undefined ? { source: a.source } : {}) }])) }));
  files.set("mcp.json", json({ ...header(set), tools: agentDoors(set).map(toMcpTool), refusals: refusals(set) }));
  files.set("webmcp.json", json({ ...header(set), tools: agentDoors(set).map(toWebMcpTool), refusals: refusals(set) }));
  files.set("web.ts", renderWeb(set));
  files.set("OuroActions.swift", renderSwift(set));
  files.set("OuroActionsReins.swift", renderReins(set));
  return files;
}

/**
 * A generated file without its generator's version: `ouro-actions 1.4.0`, `ouro-actions-windows 1.4.0` and the A2UI
 * catalog's `ouro-a2ui 1.4.0` read as their names alone.
 */
const unstamped = (text: string) => text.replace(/\b(ouro-actions(?:-[a-z]+)*|ouro-a2ui) \d+\.\d+\.\d+\b/g, "$1");

/**
 * How a generated file differs from what its generator writes, at its first line that differs once the generator's
 * stamp is set aside, or undefined when they match. A file that differs only by an older release's stamp matches, and a
 * real drift is named at its own line, not the stamp's (ouro-ui-core#123). `words` say what the file drifted from and
 * how to fix it; the default is an action projection's. Every projection's check uses it (this file's, Windows',
 * Android's and the in-turn tools'), and so does the A2UI catalog's, with its own words (ouro-ui-core#209).
 */
export function driftOf(
  path: string,
  expected: string,
  found: string,
  words: { from: string; fix: string } = { from: "its declaration", fix: "change the declaration and run generate; never edit a generated file" },
): string | undefined {
  if (found === expected || unstamped(found) === unstamped(expected)) return undefined;
  // Line numbers are the same either way: a stamp is within one line.
  const a = expected.split("\n");
  const b = found.split("\n");
  let i = 0;
  while (i < a.length && b[i] !== undefined && unstamped(a[i]!) === unstamped(b[i]!)) i++;
  return `${path}:${i + 1}: drifted from ${words.from}: expected ${JSON.stringify(a[i] ?? "<end of file>")}, found ${JSON.stringify(b[i] ?? "<end of file>")}. Fix: ${words.fix}.`;
}

/** Every way `found` differs from what the set generates: a missing, extra or different file, at its first differing line. `only` checks just those files. */
export function checkGenerated(set: ActionSet, found: ReadonlyMap<string, string>, only?: ReadonlySet<string>): string[] {
  const expected = renderActions(set);
  const problems: string[] = [];
  for (const [path, text] of expected) {
    if (only && !only.has(path)) continue;
    const have = found.get(path);
    if (have === undefined) {
      problems.push(`${path}: missing. Fix: run generate.`);
      continue;
    }
    const drift = driftOf(path, text, have);
    if (drift) problems.push(drift);
  }
  for (const path of found.keys()) if (!expected.has(path)) problems.push(`${path}: not generated from any declaration. Fix: delete it, or declare what it holds.`);
  return problems;
}

const MCP_HINT_DEFAULTS: Readonly<Record<string, boolean>> = Object.freeze({ readOnlyHint: false, destructiveHint: true, openWorldHint: true, idempotentHint: false });
const sortKeys = (v: unknown): unknown =>
  Array.isArray(v) ? v.map(sortKeys) : v && typeof v === "object" ? Object.fromEntries(Object.keys(v).sort().map((k) => [k, sortKeys((v as Record<string, unknown>)[k])])) : v;
const same = (a: unknown, b: unknown) => JSON.stringify(sortKeys(a)) === JSON.stringify(sortKeys(b));

/**
 * Every way a live MCP server's tools differ from the declarations: a declared tool missing or with another
 * description, input schema or annotations; a person-only action listed as a tool; a tool nobody declared. `tools` is
 * a `tools/list` result (`{ tools: [...] }`) or its array.
 */
export function compareMcp(set: ActionSet, tools: unknown, options: { undeclared?: readonly string[] } = {}): string[] {
  const list = Array.isArray(tools) ? tools : (tools as { tools?: unknown })?.tools;
  if (!Array.isArray(list)) return ["tools: is not a tools/list result. Fix: pass the server's tools/list result, { tools: [...] }."];
  const live = new Map<string, Record<string, unknown>>();
  const problems: string[] = [];
  list.forEach((t: unknown, i: number) => {
    if (typeof t !== "object" || t === null || typeof (t as Record<string, unknown>)["name"] !== "string") return void problems.push(`tools[${i}]: is not a tool with a name. Fix: serve each tool as { name, description, inputSchema, annotations }.`);
    const name = (t as { name: string }).name;
    if (live.has(name)) problems.push(`${name}: the server lists it twice. Fix: list each tool once.`);
    live.set(name, t as Record<string, unknown>);
  });
  for (const a of set.actions) {
    const t = live.get(a.id);
    if (a.consent === "person-only") {
      if (t) problems.push(`${a.id}: is person-only but the server lists it as a tool. Fix: unlist it; a call answers the refusal in mcp.json.`);
      continue;
    }
    if (!t) {
      problems.push(`${a.id}: declared but the server doesn't list it. Fix: serve the tool from mcp.json.`);
      continue;
    }
    const want = toMcpTool(a);
    if (t["description"] !== want.description) problems.push(`${a.id}: description drifted: expected ${JSON.stringify(want.description)}, found ${JSON.stringify(t["description"])}. Fix: serve the declaration's agent description.`);
    if (!same(t["inputSchema"], want.inputSchema)) problems.push(`${a.id}: input schema drifted: expected ${JSON.stringify(sortKeys(want.inputSchema))}, found ${JSON.stringify(sortKeys(t["inputSchema"]))}. Fix: serve the declaration's input schema.`);
    const ann = (t["annotations"] ?? {}) as Record<string, unknown>;
    // A missing hint means MCP's default, which a client acts on: readOnlyHint false, destructiveHint and openWorldHint true.
    const wanted = want.annotations as unknown as Record<string, boolean | undefined>;
    for (const [k, fallback] of Object.entries(MCP_HINT_DEFAULTS)) if ((ann[k] ?? fallback) !== (wanted[k] ?? fallback)) problems.push(`${a.id}: annotation ${k} is ${k in ann ? JSON.stringify(ann[k]) : `missing (MCP's default, ${MCP_HINT_DEFAULTS[k]})`}, the declaration (consent "${a.consent}"${a.destructive ? ", destructive" : ""}${a.idempotent ? ", idempotent" : ""}) says ${wanted[k] ?? fallback}. Fix: serve the declaration's annotations.`);
  }
  // An app moving onto actions one tool at a time names the tools it hasn't declared yet. The list can only shrink: a
  // name on it that is now declared, or no longer served, is a problem too.
  const undeclared = new Set(options.undeclared ?? []);
  for (const name of live.keys()) if (!set.actions.some((a) => a.id === name) && !undeclared.has(name)) problems.push(`${name}: the server lists a tool no declaration has. Fix: declare it with defineAction.`);
  for (const name of undeclared) {
    if (set.actions.some((a) => a.id === name)) problems.push(`${name}: is declared, so it isn't undeclared any more. Fix: take it off the undeclared list.`);
    else if (!live.has(name)) problems.push(`${name}: is on the undeclared list but the server doesn't list it. Fix: take it off the undeclared list.`);
  }
  return problems;
}

// ---------------------------------------------------------------------------------------------------------------
// The report: what `check --report` writes, in the shape of the Ouro AX X-ray's report.json
// ---------------------------------------------------------------------------------------------------------------

/** One claim of the action claim set (standard/ax/actions.claims.json), as the report needs it. */
export interface ReportClaim {
  id: string;
  tier: "must" | "should";
  rule: string;
}

export interface ActionsReport {
  tool: "ouro-actions";
  checker: { version: string };
  at: string;
  claimSet: { name: "actions"; version: string };
  target: { app: { name: string }; set: string; commit: string | null };
  summary: { claims: number; holding: number; must: number; mustHolding: number; checks: number };
  claims: { id: string; tier: "must" | "should"; holds: boolean; problems: string[] }[];
}

const parseJson = (text: string | undefined): Record<string, unknown> | null => {
  if (text === undefined) return null;
  try {
    const value: unknown = JSON.parse(text);
    return value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
  } catch {
    return null;
  }
};
const toolsOf = (doc: Record<string, unknown> | null): Record<string, unknown>[] => (Array.isArray(doc?.["tools"]) ? (doc!["tools"] as Record<string, unknown>[]) : []);
const hintsOf = (doc: Record<string, unknown> | null, name: string): Record<string, unknown> | null => {
  const tool = toolsOf(doc).find((t) => t["name"] === name);
  return tool && typeof tool["annotations"] === "object" ? (tool["annotations"] as Record<string, unknown>) : null;
};
const has = (doc: Record<string, unknown> | null, key: string, name: string) => Boolean(doc && typeof doc[key] === "object" && doc[key] !== null && name in (doc[key] as object));

/**
 * Proves the action claim set's claims on a set's committed projections (the folder `generate` wrote), each from what
 * the files say: projections that equal their declaration; person-only actions offered on no agent door and refused on
 * each; consequential actions marked so on every door, and confirmed in the App Intent. The result is shaped like the
 * Ouro AX X-ray's report.json, so CI uploads it beside an X-ray report and the adoption ledger reads both.
 */
export function actionsReport(set: ActionSet, found: ReadonlyMap<string, string>, claims: readonly ReportClaim[], options: { claimSetVersion: string; app?: string; commit?: string | null; now?: () => Date }): ActionsReport {
  const mcp = parseJson(found.get("mcp.json"));
  const webmcp = parseJson(found.get("webmcp.json"));
  const commands = parseJson(found.get("commands.json"));
  const swift = found.get("OuroActions.swift");
  const commandOf = (a: Action) => (Array.isArray(commands?.["commands"]) ? (commands!["commands"] as Record<string, unknown>[]) : []).find((c) => c["name"] === a.cliWords);
  const proofs: Record<string, () => string[]> = {
    "action.projections-match": () => checkGenerated(set, found),
    "action.one-declaration": () => checkGenerated(set, found).length ? [`the committed projections are not all generated from ${set.name}'s declarations. Fix: run generate.`] : [],
    "action.person-only-refuses": () =>
      set.actions.filter((a) => a.consent === "person-only").flatMap((a) => [
        ...(toolsOf(mcp).some((t) => t["name"] === a.id) ? [`${a.id}: mcp.json offers it as a tool. Fix: run generate.`] : []),
        ...(toolsOf(webmcp).some((t) => t["name"] === a.id) ? [`${a.id}: webmcp.json offers it as a tool. Fix: run generate.`] : []),
        ...(has(mcp, "refusals", a.id) ? [] : [`${a.id}: mcp.json does not refuse it. Fix: run generate.`]),
        ...(has(webmcp, "refusals", a.id) ? [] : [`${a.id}: webmcp.json does not refuse it. Fix: run generate.`]),
        ...(has(commands, "personOnly", a.cliWords) && !commandOf(a) ? [] : [`${a.id}: commands.json does not refuse "${a.cliWords}". Fix: run generate.`]),
        ...(swift !== undefined && swift.includes(`struct ${a.names.pascal}Intent:`) ? [`${a.id}: OuroActions.swift has an App Intent for it. Fix: run generate.`] : []),
      ]),
    "action.consequential-confirms": () =>
      set.actions.filter((a) => a.consent === "consequential").flatMap((a) => {
        const swiftIntent = swift === undefined ? null : swift.slice(swift.indexOf(`struct ${a.names.pascal}Intent:`), swift.indexOf("\n}\n", swift.indexOf(`struct ${a.names.pascal}Intent:`)));
        return [
          ...(hintsOf(mcp, a.id)?.["destructiveHint"] === true ? [] : [`${a.id}: mcp.json does not mark it destructive. Fix: run generate.`]),
          ...(hintsOf(webmcp, a.id)?.["consequentialHint"] === true ? [] : [`${a.id}: webmcp.json does not mark it consequential. Fix: run generate.`]),
          ...(commandOf(a)?.["effect"] === "others" ? [] : [`${a.id}: commands.json does not give "${a.cliWords}" the effect "others", so the CLI does not say that other people see it. Fix: run generate.`]),
          ...(swiftIntent === null || swiftIntent.includes("requestConfirmation(") ? [] : [`${a.id}: its App Intent does not call requestConfirmation. Fix: run generate.`]),
        ];
      }),
    "action.agent-description": () => set.actions.filter((a) => !a.agent?.trim()).map((a) => `${a.id}: has no agent description. Fix: write one line for a model in agent.`),
    "action.gate-source": () =>
      set.actions
        .filter((a) => (a.consent === "consequential" || a.consent === "person-only") && !isGateSource(a.source))
        .map((a) => `${a.id}: it is ${a.consent}, so it can stop the agent, and no source links to a page that shows whose decision that is. Fix: source: "https://<the page that shows it>", or consent "write" with reaches: "others".`),
  };
  const results = claims.map((c) => {
    const problems = proofs[c.id]?.() ?? [`no check in ouro-actions ${ACTIONS_VERSION} proves ${c.id}. Fix: use the ouro-actions from the same core release as the claim set.`];
    return { id: c.id, tier: c.tier, holds: problems.length === 0, problems };
  });
  const musts = results.filter((r) => r.tier === "must");
  return {
    tool: "ouro-actions",
    checker: { version: ACTIONS_VERSION },
    at: (options.now ?? (() => new Date()))().toISOString(),
    claimSet: { name: "actions", version: options.claimSetVersion },
    target: { app: { name: options.app ?? set.tool ?? set.name }, set: set.name, commit: options.commit ?? null },
    summary: { claims: results.length, holding: results.filter((r) => r.holds).length, must: musts.length, mustHolding: musts.filter((r) => r.holds).length, checks: results.length },
    claims: results,
  };
}

// ---------------------------------------------------------------------------------------------------------------
// The CLI
// ---------------------------------------------------------------------------------------------------------------

const count = (n: number, noun: string) => `${n} ${noun}${n === 1 ? "" : "s"}`;

async function loadSet(path: string): Promise<ActionSet> {
  const mod = (await import(pathToFileURL(resolve(path)).href)) as { default?: ActionSet };
  const set = mod.default;
  if (!set || !Array.isArray(set.actions) || typeof set.name !== "string") throw new Error(`${path}: has no default export from defineActions. Fix: export default defineActions("<name>", [ ... ]).`);
  return set;
}

async function readDir(dir: string): Promise<Map<string, string>> {
  const found = new Map<string, string>();
  let entries: string[];
  try {
    entries = await readdir(dir);
  } catch {
    return found;
  }
  for (const name of entries.sort()) {
    if (name.startsWith(".")) continue;
    const text = await readFile(join(dir, name), "utf8").catch((error: { code?: string }) => (error.code === "EISDIR" ? null : Promise.reject(error)));
    if (text !== null) found.set(name, text);
  }
  return found;
}

const USAGE = "usage: node ouro-actions.mts generate <actions.mts> <dir> [--targets <names>] | check <actions.mts> <dir> [--targets <names>] [--report <report.json> [--claims <actions.claims.json>] [--app <name>] [--commit <sha>]] | compare-mcp <actions.mts> <tools.json> [--undeclared <names.json>]";

const REPORT_FLAGS = ["--report", "--claims", "--app", "--commit", "--targets"];

/** The projections `--targets` names, by the short name a person types (`mcp,actions`), and the file each writes. */
export const PROJECTIONS: Readonly<Record<string, string>> = Object.freeze({
  actions: "actions.json",
  commands: "commands.json",
  mcp: "mcp.json",
  webmcp: "webmcp.json",
  web: "web.ts",
  swift: "OuroActions.swift",
  reins: "OuroActionsReins.swift",
});

/** The files a `--targets` list names, or every file when it is absent. Unknown names fail with the list of names. */
export function targetFiles(targets: string | undefined): Set<string> | undefined {
  if (targets === undefined) return undefined;
  const names = targets.split(",");
  const unknown = names.filter((n) => !(n in PROJECTIONS));
  if (unknown.length || names.length === 0) throw new Error(`--targets: ${unknown.length ? unknown.join(", ") : "is empty"} is not a projection. Fix: use any of ${Object.keys(PROJECTIONS).join(", ")}.`);
  return new Set(names.map((n) => PROJECTIONS[n]!));
}

/** check's options after its two arguments: each of --report, --claims, --app and --commit at most once with a value; null when they are not. */
function reportOptions(rest: readonly string[]): Record<string, string> | null {
  const options: Record<string, string> = {};
  for (let i = 0; i < rest.length; i += 2) {
    const [flag, value] = [rest[i]!, rest[i + 1]];
    if (!REPORT_FLAGS.includes(flag) || value === undefined || flag in options) return null;
    options[flag] = value;
  }
  const keys = Object.keys(options);
  return keys.length && !("--report" in options) && keys.some((k) => k !== "--targets") ? null : options;
}

/** Runs the CLI; returns the exit code: 0 clean, 1 drift, 2 usage. */
export async function main(argv: readonly string[], io: { out(s: string): void; err(s: string): void }): Promise<number> {
  const [cmd, declarations, target, flag, flagValue, ...rest] = argv;
  const report = cmd === "check" ? reportOptions(argv.slice(3)) : null;
  const flagOk = flag === undefined || (cmd === "compare-mcp" && flag === "--undeclared" && flagValue !== undefined && rest.length === 0) || (cmd === "generate" && flag === "--targets" && flagValue !== undefined && rest.length === 0) || report !== null;
  if (!cmd || !declarations || !target || !["generate", "check", "compare-mcp"].includes(cmd) || !flagOk) {
    io.err(`${USAGE}\n`);
    return 2;
  }
  const set = await loadSet(declarations);
  let only: Set<string> | undefined;
  try {
    only = cmd === "generate" ? targetFiles(flag === "--targets" ? flagValue : undefined) : targetFiles(report?.["--targets"]);
  } catch (e) {
    io.err(`ouro-actions: ${(e as Error).message}\n`);
    return 2;
  }
  if (cmd === "generate") {
    await mkdir(target, { recursive: true });
    const files = renderActions(set);
    for (const [path, text] of files) if (!only || only.has(path)) await writeFile(join(target, path), text);
    io.out(`ouro-actions: wrote ${only ? only.size : files.size} files for ${count(set.actions.length, "action")} into ${target}.\n`);
    return 0;
  }
  if (cmd === "check") {
    const found = await readDir(target);
    const problems = checkGenerated(set, found, only);
    for (const p of problems) io.err(`ouro-actions: ${p}\n`);
    if (report?.["--report"]) {
      const claimsPath = report["--claims"] ?? fileURLToPath(new URL("./actions.claims.json", import.meta.url));
      const claimSet = JSON.parse(await readFile(claimsPath, "utf8")) as { version: string; claims: ReportClaim[] };
      const written = actionsReport(set, found, claimSet.claims, { claimSetVersion: claimSet.version, app: report["--app"], commit: report["--commit"] ?? null });
      await mkdir(dirname(resolve(report["--report"])), { recursive: true });
      await writeFile(report["--report"], `${JSON.stringify(written, null, 2)}\n`);
      const { must, mustHolding, claims, holding } = written.summary;
      io.out(`ouro-actions: ${mustHolding} of ${must} must claims and ${holding} of ${claims} claims hold; wrote ${report["--report"]}.\n`);
      const broken = written.claims.filter((c) => c.tier === "must" && !c.holds);
      for (const c of broken) io.err(`ouro-actions: must claim ${c.id} does not hold: ${c.problems[0] ?? "no proof in this ouro-actions"}. See ${report["--report"]}.\n`);
      if (broken.length) return 1;
    }
    if (problems.length) return 1;
    io.out(`ouro-actions: ${count(set.actions.length, "action")}, every projection matches its declaration.\n`);
    return 0;
  }
  let undeclared: string[] | undefined;
  if (flagValue !== undefined) {
    const names: unknown = JSON.parse(await readFile(flagValue, "utf8"));
    if (!Array.isArray(names) || !names.every((n) => typeof n === "string")) {
      io.err(`ouro-actions: ${flagValue}: is not a JSON array of tool names. Fix: ["get_recipe", "create_recipe"].\n`);
      return 2;
    }
    undeclared = names;
  }
  const problems = compareMcp(set, JSON.parse(await readFile(target, "utf8")), { undeclared });
  for (const p of problems) io.err(`ouro-actions: ${p}\n`);
  if (problems.length) return 1;
  io.out(`ouro-actions: ${count(set.actions.length, "action")}, the live tools match their declarations.\n`);
  return 0;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main(process.argv.slice(2), { out: (s) => process.stdout.write(s), err: (s) => process.stderr.write(s) }).then(
    (code) => process.exit(code),
    (error: unknown) => {
      process.stderr.write(`ouro-actions: ${error instanceof Error ? error.message : String(error)}\n`);
      process.exit(1);
    },
  );
}
