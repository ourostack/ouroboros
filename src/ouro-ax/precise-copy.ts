export { BARE_FAILURE, CAUSE_MARKER, checkFailureCopyAllow, FAILURE_KEYS, LEAD_FAILURE, NOT_A_CAUSE, NOT_BARE_LEADS, PRECISE_FAILURE_KEY, preciseFailureProblem, statesCause, VAGUE_CAUSE, VAGUE_FAILURE_PHRASES, vagueFailureIn, vagueFailuresIn, wordsForPersonIn, wordsForPersonsIn };
export type { FailureCopyAllow, VagueFailureFinding, VagueFailuresOptions, WordsForPerson };

// The export list comes first because the shadcn CLI drops comments before a file's
// first statement, which would take the JSDoc below with it.

/**
 * A failure says what happened and precisely why (the system and its answer: "The mail service says this file was
 * deleted"), who or what caused it where that is known, and the next step as a working action. "Couldn't show this
 * picture" leaves the agent guessing at the cause and at what to tell the person. When the cause is unknown, the message
 * says what was tried and what came back.
 *
 * Vague: "couldn't", "could not", "something went wrong", "unable to", "failed to load", "an error occurred", and a
 * text that is only a bare "Error" or "Upload failed", unless the cause follows the phrase in the same sentence ("Couldn't send:
 * you're offline. Try again when you're back online.", "… because …"; not "Couldn't send: try again"). A negation or an action before the word ("No errors", "Retry failed") passes. The source rules kit (ouro-source-rules) keeps the identical
 * list for an app's UI copy; change both together. A text that is precise and still holds a phrase ("The card service
 * says your card could not be charged. Use another card.") goes on an allow-list, each entry with its reason.
 *
 * @claim "A negation or an action before the word" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::finds each vague phrase and a bare failure, and lets precise copy and allowed text through)
 * @claim "unless the cause follows the phrase" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::finds each vague phrase and a bare failure, and lets precise copy and allowed text through)
 * @claim "goes on an allow-list, each entry with its reason" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::an allow-list needs a match and a reason in every entry)
 * @claim "The source rules kit (ouro-source-rules) keeps the identical list" scripts/ax.test.mjs verify:testExists(scripts/ax.test.mjs::the precise-copy list keeps the source rules kit's phrases)
 */
interface FailureCopyAllow {
  /** Part of the text, case-sensitive: a text that holds it passes. */
  match: string;
  /** Why this wording is precise. */
  reason: string;
}

interface VagueFailureFinding {
  /** The phrase, by its name ("could not", "bare error"). */
  phrase: string;
  /** Where in the value, such as `error.message`; "" for a string on its own. */
  where: string;
  /** The whole message the phrase is in. */
  text: string;
  /** The allow-list entry that lets it through, or null. */
  allowed: FailureCopyAllow | null;
}

interface VagueFailuresOptions {
  /** Read only what speaks to the agent or the person ({@link FAILURE_KEYS}), as in a read's `--json`, whose other fields are the person's data. */
  messagesOnly?: boolean;
  allow?: readonly FailureCopyAllow[];
}

/** A phrase's name, then its pattern. */
const VAGUE_FAILURE_PHRASES: readonly (readonly [string, RegExp])[] = Object.freeze([
  ["couldn't", /\bcouldn[’']?t\b/i],
  ["could not", /\bcould not\b/i],
  ["something went wrong", /\bsomething went wrong\b/i],
  ["unable to", /\bunable to\b/i],
  ["failed to load", /\bfailed to load\b/i],
  ["an error occurred", /\ban? (?:unknown |unexpected )?error (?:has )?occurred\b|\ban (?:unknown|unexpected) error\b/i],
] as const);

/**
 * A bare failure: the whole text is "error" or "failed" (or "failure"), at most two words before it, or "Error:" with nothing after.
 *
 * @claim "at most two words before it" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::finds each vague phrase and a bare failure, and lets precise copy and allowed text through)
 */
const BARE_FAILURE = /^[^\p{L}\p{N}]*(?:(?:\p{L}[\p{L}'’-]*\s+){0,2}(?:error|errors|failed|failure)|error\s*:)[^\p{L}\p{N}]*$/iu;

/** What marks a failure's cause after the phrase, in the same sentence: a colon, a dash or "because". */
const CAUSE_MARKER = /:|\s[—–-]\s|\bbecause\b/iu;

/**
 * First words that make the words after a marker a next step ("try again") or a vague word ("error") in place of a cause.
 *
 * @claim "First words that make the words after a marker a next step" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::finds each vague phrase and a bare failure, and lets precise copy and allowed text through)
 */
const NOT_A_CAUSE: readonly string[] = Object.freeze(["try", "please", "retry", "contact", "see", "error", "errors", "unknown", "failed", "failure"]);

/**
 * A cause that names nothing: the whole of it is "it broke", "it didn't work", "there was a problem", "an issue occurred"
 * and the like, so it says neither what failed nor why. A cause that goes on ("it failed because the disk is full") names
 * something and passes.
 *
 * @claim "A cause that names nothing" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::finds each vague phrase and a bare failure, and lets precise copy and allowed text through)
 */
const VAGUE_CAUSE = /^[^\p{L}\p{N}]*(?:(?:it|this|that|something)\s+(?:broke|failed|crashed|errored|stopped(?:\s+working)?|went\s+wrong|(?:didn[’']?t|did\s+not|doesn[’']?t|does\s+not)\s+work|(?:isn[’']?t|is\s+not)\s+working)|there\s+(?:was|is)\s+(?:an?\s+)?(?:problem|issue|error)|an?\s+(?:problem|issue|error)\s+(?:has\s+)?(?:occurred|happened))[^\p{L}\p{N}]*$/iu;

/** A failure that leads the text ("Error: …", "Upload failed - …"), held to the same test as a phrase; the group is the marker. */
const LEAD_FAILURE = /^[^\p{L}\p{N}]*(?:\p{L}[\p{L}'’-]*\s+){0,2}(?:error|errors|failed|failure)\s*(:|\s[—–-]\s)/iu;

/**
 * Words before "error" or "failed" that make the text other than a failure: a negation ("No errors") or an action ("Retry failed").
 *
 * @claim "that make the text other than a failure" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::finds each vague phrase and a bare failure, and lets precise copy and allowed text through)
 */
const NOT_BARE_LEADS: readonly string[] = Object.freeze(["no", "nothing", "zero", "none", "show", "hide", "retry", "clear"]);

/**
 * The fields of an answer that speak to the agent or the person: a refusal's or an outcome's `error`, `human` (its
 * `reason` and `resume`), next steps and fixes, and in an Ouro AX answer (one with an `ax` field: an outcome, a checks
 * report) its `summary` and each finding's `detail`.
 *
 * @claim "each finding's `detail`" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::walks a value, reading an outcome's error, human reason and summary and a checks report's findings, not the person's data)
 */
const FAILURE_KEYS: ReadonlySet<string> = new Set(["error", "human", "reason", "next", "fix", "resume"]);
const AX_KEYS: ReadonlySet<string> = new Set(["summary", "detail"]);
/** The field on an outcome's `error` or `human`, or a checks row, that says why its short failure text is precise. */
const PRECISE_FAILURE_KEY = "preciseFailure";

/**
 * What is wrong with a record's `preciseFailure`, or null when the field is absent or holds a reason. A blank or
 * non-text value is skipped, so the detectors keep reading the record's text.
 *
 * @example
 * preciseFailureProblem({ code: "x", preciseFailure: " " }); // "preciseFailure needs a reason in words"
 */
function preciseFailureProblem(record: Record<string, unknown>): string | null {
  const reason = record[PRECISE_FAILURE_KEY];
  return reason === undefined || (typeof reason === "string" && reason.trim().length > 0) ? null : "preciseFailure needs a reason in words";
}

/** A code or a status ("failed", "not_found"), not copy. */
const TOKEN = /^[a-z][\w.:-]*$/;

/**
 * The vague failure phrase in a message, by its name, or null when there is none or an allow-list entry lets it
 * through. A text that is only "Error" or "Upload failed" is "bare error" or "bare failed".
 *
 * @claim "or null when there is none or an allow-list entry lets it through" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::finds each vague phrase and a bare failure, and lets precise copy and allowed text through)
 *
 * @example
 * vagueFailureIn("Couldn't show this picture"); // "couldn't"
 * vagueFailureIn("The photo service says this picture was deleted. Ask its owner to share it again."); // null
 */
function vagueFailureIn(text: string, allow: readonly FailureCopyAllow[] = []): string | null {
  const phrase = phraseIn(text);
  return phrase && !allowedBy(text, allow) ? phrase : null;
}

const SENTENCE_END = /[.!?](?=\s|$)/u;
const WORD = /\p{L}[\p{L}\p{N}'’-]*/gu;
const wordsOf = (text: string) => text.toLowerCase().match(WORD) ?? [];

/**
 * Whether the text after a failure phrase states the cause in the same sentence: after a colon, a dash or "because", a
 * substitution (`${…}`) or at least two words whose first is not in {@link NOT_A_CAUSE}, that are not a cause naming nothing
 * ({@link VAGUE_CAUSE}), with no vague phrase in it.
 *
 * @claim "at least two words whose first is not in" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::finds each vague phrase and a bare failure, and lets precise copy and allowed text through)
 *
 * @example
 * statesCause(" send: you're offline. Try again later."); // true
 * statesCause(" send: try again."); // false
 */
function statesCause(rest: string): boolean {
  const sentence = rest.split(SENTENCE_END)[0]!;
  const marker = CAUSE_MARKER.exec(sentence);
  if (!marker) return false;
  const cause = sentence.slice(marker.index + marker[0].length);
  if (cause.includes("${…}")) return true;
  const words = wordsOf(cause);
  return words.length >= 2 && !NOT_A_CAUSE.includes(words[0]!) && !VAGUE_CAUSE.test(cause) && !VAGUE_FAILURE_PHRASES.some(([, pattern]) => pattern.test(cause));
}

function phraseIn(text: string): string | null {
  const trimmed = text.trim();
  if (TOKEN.test(trimmed)) return null;
  const found = VAGUE_FAILURE_PHRASES.find(([, pattern]) =>
    [...text.matchAll(new RegExp(pattern.source, `${pattern.flags}g`))].some((match) => !statesCause(text.slice(match.index + match[0].length))),
  );
  if (found) return found[0];
  const word = (failure: string) => (/\berrors?\b/i.test(failure) ? "bare error" : "bare failed");
  const lead = LEAD_FAILURE.exec(trimmed);
  if (lead && !wordsOf(lead[0]).some((w) => NOT_BARE_LEADS.includes(w))) return statesCause(trimmed.slice(lead[0].length - lead[1]!.length)) ? null : word(lead[0]);
  if (!BARE_FAILURE.test(trimmed)) return null;
  if (wordsOf(trimmed).slice(0, -1).some((w) => NOT_BARE_LEADS.includes(w))) return null;
  return word(trimmed);
}

const allowedBy = (text: string, allow: readonly FailureCopyAllow[]) => allow.find((entry) => text.includes(entry.match)) ?? null;

/**
 * Every vague failure message in a value: a message, a `help --json`, an outcome, a refusal or a checks report. A
 * finding an allow-list entry lets through carries the entry. With `messagesOnly`, only what is under
 * {@link FAILURE_KEYS}, and an Ouro AX answer's `summary` and `detail`; a `code` is never read. A record with a
 * `preciseFailure` reason (an outcome's `error` or `human`, a checks row) lets its own short texts, and a list of them, through, with
 * the reason carried as the allow entry; the X-ray's `copy.precise-failure` reads the same list.
 *
 * @claim "a `code` is never read" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::walks a value, reading an outcome's error, human reason and summary and a checks report's findings, not the person's data)
 * @claim "Every vague failure message in a value" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::walks a value, reading an outcome's error, human reason and summary and a checks report's findings, not the person's data)
 *
 * @example
 * vagueFailuresIn({ ax: "outcome/1", state: "failed", summary: "Not sent", error: { code: "send_failed", message: "Something went wrong" } }, { messagesOnly: true });
 * // [{ phrase: "something went wrong", where: "error.message", text: "Something went wrong", allowed: null }]
 */
function vagueFailuresIn(value: unknown, options: VagueFailuresOptions = {}): VagueFailureFinding[] {
  const out: VagueFailureFinding[] = [];
  const visit = (v: unknown, where: string, speaks: boolean, ax: boolean, why: string | null = null): void => {
    if (typeof v === "string") {
      const phrase = speaks ? phraseIn(v) : null;
      if (phrase) out.push({ phrase, where, text: v, allowed: why ? { match: v, reason: why } : allowedBy(v, options.allow ?? []) });
      return;
    }
    if (Array.isArray(v)) return v.forEach((x, i) => visit(x, `${where}[${i}]`, speaks, ax, why));
    if (typeof v !== "object" || v === null) return;
    const record = v as Record<string, unknown>;
    const inAx = ax || typeof record["ax"] === "string";
    const reason = record[PRECISE_FAILURE_KEY];
    const own = typeof reason === "string" && reason.trim() ? reason.trim() : null;
    for (const [k, x] of Object.entries(record)) {
      if (k === "code" || k === PRECISE_FAILURE_KEY) continue;
      visit(x, where ? `${where}.${k}` : k, speaks || FAILURE_KEYS.has(k) || (inAx && AX_KEYS.has(k)), inAx, own);
    }
  };
  visit(value, "", !options.messagesOnly, false);
  return out;
}

/**
 * An allow-list read from JSON, checked: a list of `{ match, reason }`, each with a non-empty `match` and a `reason`.
 * Throws naming each entry that is not one, with the fix.
 *
 * @claim "each with a non-empty `match` and a `reason`" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::an allow-list needs a match and a reason in every entry)
 * @claim "Throws naming each entry that is not one" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::an allow-list needs a match and a reason in every entry)
 *
 * @example
 * checkFailureCopyAllow([{ match: "could not be charged", reason: "names the card service and its answer" }]);
 */
function checkFailureCopyAllow(value: unknown): FailureCopyAllow[] {
  const shape = '{ "match": "<part of the text>", "reason": "<why this wording is precise>" }';
  if (!Array.isArray(value)) throw new Error(`the failure copy allow-list is a list. Fix: [${shape}].`);
  const problems = value.flatMap((entry: unknown, i: number) => {
    const e = entry as Partial<FailureCopyAllow> | null;
    const ok = typeof e === "object" && e !== null && typeof e.match === "string" && e.match.length > 0 && typeof e.reason === "string" && e.reason.trim().length > 0;
    return ok ? [] : [`entry ${i} ${JSON.stringify(entry)} needs a non-empty "match" and a "reason". Fix: ${shape}.`];
  });
  if (problems.length) throw new Error(`the failure copy allow-list has ${problems.length} problem${problems.length === 1 ? "" : "s"}:\n${problems.join("\n")}`);
  return value as FailureCopyAllow[];
}

/** Ready-made words an agent is handed to say to the person. */
interface WordsForPerson {
  /** The part that hands them over. */
  match: string;
  /** Where in the value, such as `next[0].why`; "" for a string on its own. */
  where: string;
  /** The whole message it is in. */
  text: string;
  /** The allow-list entry that lets it through, or null. */
  allowed: FailureCopyAllow | null;
}

const PERSON_NOUN = String.raw`(?:(?:the |your |this |an? )?(?:person|people|users?|owner|human|operator|customer|caller|sender)\b)`;
const PERSON = String.raw`(?:${PERSON_NOUN}|(?:them|him|her)\b)`;
const QUOTED = String.raw`(?:["“]([^"”\n]+)["”]|'((?:[^'\n]|'(?=\w))+)'(?!\w))`;
/** Where an order can start: a line, a sentence or a clause, which leaves out "The page will tell the user …" and "You can't tell them …". */
const ORDER = String.raw`(?:(?<=^\s*|[.!?;:,]\s+)|(?<=\b(?:[Ss]o|[Tt]hen|[Aa]nd|[Oo]r|[Pp]lease)\s))`;
/** What may stand between the order and the sentence. Anything else names something: "Tell them the note "Dinner on Friday" is gone". */
const LEAD_IN = String.raw`(?:[\s:,]+(?:exactly|that|this|the following|something like|verbatim|word for word)\b)*(?:[\s:,]+|[^."“”\n]{0,40}\bsuch as:\s*)`;
/** An order to say something to the person, then a sentence in quotes: `Tell the user: "Your file is ready."`. */
const HANDED_WORDS = new RegExp(String.raw`${ORDER}(?:(?:[Tt]ell|[Ii]nform|[Nn]otify|[Ww]arn|[Rr]emind|[Aa]sk) ${PERSON}|[Ll]et ${PERSON} know\b|(?:[Ss]ay|[Rr]eply|[Rr]espond|[Aa]nswer|[Rr]elay|[Ww]rite)(?: this)?(?: back)? to ${PERSON}|(?:[Ss]ay|[Rr]espond with|[Rr]eply with|[Aa]nswer with)\b)${LEAD_IN}${QUOTED}`, "gmu");
const UNCHANGED = String.raw`\b(?:verbatim|word for word|(?:in |with )?(?:exactly )?these (?:exact )?words)\b`;
/** An order to pass words on to the person unchanged. */
const UNCHANGED_WORDS = new RegExp(String.raw`${ORDER}(?:(?:tell|give|read) ${PERSON_NOUN}[^.\n]{0,60}${UNCHANGED}|(?:relay|repeat|pass|reply|respond|say|send|read|give|show)\b[^.\n]{0,60}(?:\bto ${PERSON}[^.\n]{0,30}${UNCHANGED}|${UNCHANGED}[^.\n]{0,30}\bto ${PERSON}))`, "gimu");
/** "To confirm, reply with …" asks for the person's own yes, in the words the tool needs. */
const CONFIRMS = /\b[Tt]o (?:confirm|approve|agree|cancel|go ahead|continue)\b[^.\n]*$/u;

/**
 * Where a message hands the agent a ready-made sentence for the person, or null. The agent does its own talking: a tool
 * gives it what happened, what was tried and what it can do next, and it tells the person in its own words. Asking it to
 * tell them, with no sentence to repeat, passes, and so do a quoted name or command of up to three words and an order not
 * to do it.
 *
 * @claim "Asking it to tell them, with no sentence to repeat, passes" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::finds a ready-made sentence for the person, and lets facts, names and commands through)
 *
 * @example
 * wordsForPersonIn('Not sent. Tell the user: "Your note could not be sent right now."'); // 'Tell the user: "Your note could not be sent right now."'
 * wordsForPersonIn("Not sent: the mail service is offline. Tell them, or try again with notes send n1."); // null
 */
function wordsForPersonIn(text: string): string | null {
  const told = (m: RegExpMatchArray) => !CONFIRMS.test(text.slice(0, m.index));
  const handed = [...text.matchAll(HANDED_WORDS)].find((m) => told(m) && wordsOf(m[1] ?? m[2]!).length > 3);
  const unchanged = [...text.matchAll(UNCHANGED_WORDS)].find(told);
  return (handed ?? unchanged)?.[0] ?? null;
}

/**
 * Every ready-made sentence for the person in a value, read as {@link vagueFailuresIn} reads it: with `messagesOnly`, only
 * the fields that speak to the agent, never the person's data. In an answer with a `status`, its own `message`, `note`,
 * `hint` and `…_note` speak to the agent too; what happened while it waited (`events`) doesn't. A finding an allow-list
 * entry lets through carries the entry, for words that have to be exact, such as a consent somebody agrees to.
 *
 * @claim "never the person's data" registry/ouro/ax/precise-copy.test.mts verify:testExists(registry/ouro/ax/precise-copy.test.mts::finds a ready-made sentence for the person, and lets facts, names and commands through)
 *
 * @example
 * wordsForPersonsIn({ error: { message: 'Reply to the user "We are looking into it now."' } }, { messagesOnly: true })[0]!.where; // "error.message"
 */
function wordsForPersonsIn(value: unknown, options: VagueFailuresOptions = {}): WordsForPerson[] {
  const out: WordsForPerson[] = [];
  const visit = (v: unknown, where: string, speaks: boolean, ax: boolean): void => {
    if (typeof v === "string") {
      const match = speaks ? wordsForPersonIn(v) : null;
      if (match) out.push({ match, where, text: v, allowed: allowedBy(v, options.allow ?? []) });
      return;
    }
    if (Array.isArray(v)) return v.forEach((x, i) => visit(x, `${where}[${i}]`, speaks, ax));
    if (typeof v !== "object" || v === null) return;
    const record = v as Record<string, unknown>;
    const inAx = ax || typeof record["ax"] === "string";
    const answers = !where && typeof record["status"] === "string";
    for (const [k, x] of Object.entries(record)) {
      if (options.messagesOnly && inAx && k === "events") continue;
      visit(x, where ? `${where}.${k}` : k, speaks || FAILURE_KEYS.has(k) || (inAx && AX_KEYS.has(k)) || (answers && /^(?:message|note|hint|.+_note)$/.test(k)), inAx);
    }
  };
  visit(value, "", !options.messagesOnly, false);
  return out;
}
